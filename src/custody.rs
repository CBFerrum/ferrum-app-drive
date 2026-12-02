//! What a legal hold and a retention policy mean for Drive's tree, and giving an item to someone else (design S7, 2.10
//! and 2.11).
//!
//! A hold is the platform's (`legal_hold`, placed by an administrator on a `DriveFile` or a `DriveFolder`): an item is
//! **held** when it, a folder around it, or (for a folder) anything inside it is held. A policy (`DriveRetention`) keeps
//! files for a number of days after they were created. Held and kept items are never deleted for good, never emptied
//! from the trash, and keep every version; trash, rename, move, new versions and transfer go on. Every place that
//! deletes goes through [`barrier`] (one item) or [`blocked_sql`] (a list of them), so there is one reading of "may this
//! go".

use crate::acl::{Grants, Level};
use crate::files;
use crate::ops::{self, Out, Params};
use crate::tree::{self, Item, Kind};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferrum_domain::util::elevated;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx, notify};
use serde_json::{Value, json};
use uuid::Uuid;

/// SQL: whether record `id` of `entity` is under a legal hold, as the platform's own guards ask it.
// ponytail: the guard's own query, inline; once the platform's `ferrum_record_held(tenant, entity, record)` (S7-P2) is on
// main this body is that one call.
fn record_held(tenant: &str, entity: &str, id: &str) -> String {
    format!("exists (select 1 from legal_hold h where h.tenant_id = {tenant} and h.released_at is null and h.entity = '{entity}' and h.record_id = {id})")
}

/// SQL: the item `a` (a row of its kind's table) or a folder around it is held.
pub fn held_here_sql(a: &str, kind: Kind) -> String {
    let own = record_held(&format!("{a}.tenant_id"), kind.entity(), &format!("{a}.id"));
    let above = record_held(&format!("{a}.tenant_id"), "DriveFolder", "x.id::uuid");
    format!("({own} or exists (select 1 from jsonb_array_elements_text({a}.ancestors) x(id) where {above}))")
}

/// SQL: for a folder `a`, anything inside it is held; false for a file.
pub fn held_inside_sql(a: &str, kind: Kind) -> String {
    if kind == Kind::File {
        return "false".into();
    }
    let file = record_held(&format!("{a}.tenant_id"), "DriveFile", "f.id");
    let folder = record_held(&format!("{a}.tenant_id"), "DriveFolder", "s.id");
    format!(
        "(exists (select 1 from e_drive_file f where f.tenant_id = {a}.tenant_id and f.ancestors ? {a}.id::text and {file}) \
         or exists (select 1 from e_drive_folder s where s.tenant_id = {a}.tenant_id and s.ancestors ? {a}.id::text and {folder}))"
    )
}

/// SQL: the policies in force over the file `f`: active, and covering everywhere or a folder around it.
fn in_scope(f: &str) -> String {
    format!("r.tenant_id = {f}.tenant_id and r.is_active and (r.folder is null or r.folder::text in (select jsonb_array_elements_text({f}.ancestors)))")
}

/// The same, with a minimum of days to keep.
fn covering(f: &str) -> String {
    format!("{} and r.keep_days > 0", in_scope(f))
}

/// SQL: the file `f` is still within a policy's minimum (created less than `keep_days` ago).
fn kept_file_sql(f: &str) -> String {
    format!("exists (select 1 from e_drive_retention r where {} and {f}.created_at + make_interval(days => r.keep_days) > now())", covering(f))
}

/// SQL: the item `a` is, or holds a file that is, within a policy's minimum.
pub fn kept_sql(a: &str, kind: Kind) -> String {
    match kind {
        Kind::File => kept_file_sql(a),
        Kind::Folder => {
            format!("exists (select 1 from e_drive_file kf where kf.tenant_id = {a}.tenant_id and kf.ancestors ? {a}.id::text and {})", kept_file_sql("kf"))
        }
    }
}

/// SQL: the item `a` may not be deleted for good (held or kept). For a list's `where`, so that what cannot go never
/// takes a place among what may (no starvation).
pub fn blocked_sql(a: &str, kind: Kind) -> String {
    format!("({} or {} or {})", held_here_sql(a, kind), held_inside_sql(a, kind), kept_sql(a, kind))
}

/// Why an item may not be deleted for good, in words, or `None` when it may: under a legal hold (itself, around it or
/// inside it), or kept by a policy until a date.
pub async fn barrier(tx: &mut Tx, tenant: Uuid, item: &Item) -> Result<Option<String>> {
    let sql = format!(
        "select ({}) as here, ({}) as inside from {} a where a.tenant_id = $1 and a.id = $2",
        held_here_sql("a", item.kind),
        held_inside_sql("a", item.kind),
        item.kind.table()
    );
    let held: Option<(bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql)).bind(tenant).bind(item.id).fetch_optional(&mut **tx).await?;
    match held {
        Some((true, _)) => return Ok(Some(format!("'{}' is under a legal hold; it stays until the hold is released", item.name))),
        Some((_, true)) => return Ok(Some(format!("'{}' holds items under a legal hold; they stay until the hold is released", item.name))),
        _ => {}
    }
    let until: Option<(DateTime<Utc>, String)> = sqlx::query_as(
        "select f.created_at + make_interval(days => r.keep_days) as until, r.policy_name from e_drive_file f \
         join e_drive_retention r on r.tenant_id = f.tenant_id and r.is_active and r.keep_days > 0 \
           and (r.folder is null or r.folder::text in (select jsonb_array_elements_text(f.ancestors))) \
         where f.tenant_id = $1 and (f.id = $2 or f.ancestors ? $3) and f.created_at + make_interval(days => r.keep_days) > now() \
         order by until desc limit 1",
    )
    .bind(tenant)
    .bind(item.id)
    .bind(item.id.to_string())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(until.map(|(until, policy)| format!("'{}' is kept until {} by the policy {policy}", item.name, until.format("%Y-%m-%d"))))
}

/// What may be said of a file or folder in its details: held (and by which side), and kept until when by which policy.
pub async fn details(tx: &mut Tx, tenant: Uuid, item: &Item) -> Result<Value> {
    let sql = format!(
        "select ({}), ({}) from {} a where a.tenant_id = $1 and a.id = $2",
        held_here_sql("a", item.kind),
        held_inside_sql("a", item.kind),
        item.kind.table()
    );
    let (here, inside): (bool, bool) =
        sqlx::query_as(sqlx::AssertSqlSafe(sql)).bind(tenant).bind(item.id).fetch_optional(&mut **tx).await?.unwrap_or((false, false));
    let kept: Option<(DateTime<Utc>, String)> = sqlx::query_as(
        "select f.created_at + make_interval(days => r.keep_days) as until, r.policy_name from e_drive_file f \
         join e_drive_retention r on r.tenant_id = f.tenant_id and r.is_active and r.keep_days > 0 \
           and (r.folder is null or r.folder::text in (select jsonb_array_elements_text(f.ancestors))) \
         where f.tenant_id = $1 and (f.id = $2 or f.ancestors ? $3) and f.created_at + make_interval(days => r.keep_days) > now() \
         order by until desc limit 1",
    )
    .bind(tenant)
    .bind(item.id)
    .bind(item.id.to_string())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(json!({"held": here || inside, "held_inside": inside && !here, "kept_until": kept.as_ref().map(|k| k.0), "kept_by": kept.map(|k| k.1)}))
}

/// The most days any policy keeps `file`'s versions, 0 for none.
pub async fn keep_days(tx: &mut Tx, tenant: Uuid, file: &Item) -> Result<i32> {
    Ok(sqlx::query_scalar(
        "select coalesce(max(r.keep_days), 0) from e_drive_retention r where r.tenant_id = $1 and r.is_active and r.keep_days > 0 \
         and (r.folder is null or r.folder::text in (select jsonb_array_elements_text($2::jsonb)))",
    )
    .bind(tenant)
    .bind(json!(file.ancestors))
    .fetch_one(&mut **tx)
    .await?)
}

/// Whether `file`, or a folder around it, is under a legal hold.
pub async fn is_held(tx: &mut Tx, tenant: Uuid, file: &Item) -> Result<bool> {
    let sql = format!("select {} from {} a where a.tenant_id = $1 and a.id = $2", held_here_sql("a", file.kind), file.kind.table());
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(tenant).bind(file.id).fetch_optional(&mut **tx).await?.unwrap_or(false))
}

/// A policy keeps files and trashes untouched ones: at least one of its two numbers is set.
pub struct RetentionHook;

#[async_trait]
impl DocHook for RetentionHook {
    async fn before_validate(&self, _hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let days = |k: &str| doc.get(k).and_then(Value::as_i64).unwrap_or(0);
        if days("keep_days") == 0 && days("trash_after_days") == 0 {
            return Err(Error::field("keep_days", "a policy keeps files, or trashes untouched ones, or both: set at least one of the two"));
        }
        Ok(())
    }
}

/// Retention's upkeep (U6): for each active policy that trashes, at most 200 files a run that are in scope, not in the
/// trash, not held, not checked out, without a live editor lock, and untouched for the policy's days, go to the trash
/// as the system (activity "Trash" naming the policy), each in a transaction of its own. The shortest policy over a file
/// decides.
pub async fn trash_untouched(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let due: Vec<(Uuid, String)> = {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select f.id, (array_agg(r.policy_name order by r.trash_after_days))[1] from e_drive_file f join e_drive_retention r on {} \
             where f.tenant_id = $1 and not f.trashed and r.trash_after_days > 0 and f.locked_by is null \
               and coalesce(f.modified_at, f.created_at) < now() - make_interval(days => r.trash_after_days) \
               and not ({}) and not exists (select 1 from drive_wopi_lock l where l.tenant_id = f.tenant_id and l.file = f.id and l.expires_at > now()) \
               and not exists (select 1 from e_drive_folder t where t.tenant_id = f.tenant_id and t.trashed and f.ancestors ? t.id::text) \
             group by f.id order by f.id limit 200",
            in_scope("f"),
            held_here_sql("f", Kind::File)
        )))
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows
    };
    let mut trashed = 0;
    for (id, policy) in due {
        let done: Result<bool> = async {
            let mut tx = k.db.tenant_tx(ctx.tenant).await?;
            // Still there, still out of the trash, still not held or checked out: another run or a person may have moved first.
            let Some(file) = tree::load_kind(&mut tx, ctx.tenant, Kind::File, id, true).await? else { return Ok(false) };
            if file.trashed || file.locked_by.is_some() || is_held(&mut tx, ctx.tenant, &file).await? {
                return Ok(false);
            }
            let values: Doc = [("trashed", json!(true)), ("trashed_at", json!(crate::now())), ("trashed_by", Value::Null)]
                .into_iter()
                .map(|(n, v)| (n.to_string(), v))
                .collect();
            k.update_tx(&elevated(ctx), &mut tx, "DriveFile", id, values, None).await?;
            tree::log(&mut tx, ctx, &file, "Trash", json!({"policy": policy})).await?;
            tx.commit().await?;
            Ok(true)
        }
        .await;
        match done {
            Ok(true) => trashed += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!(%id, "drive: retention could not trash a file: {e}"),
        }
    }
    Ok(trashed)
}

/// `transfer_ownership`: gives an item (and everything in it) in a personal space to another person of the workspace.
/// Its owner or a Drive administrator may; the item moves to the top of the new owner's space, counted in their quota,
/// and the old owner keeps the access asked for (`keep_access`: Edit, Comment, View or None; Edit by default). A repeat
/// finds the item already theirs and answers it unchanged.
pub async fn transfer(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, p: &Params<'_>) -> Out {
    let id = p.req_uuid("item")?;
    let to = p.req("to")?.trim().to_lowercase();
    let keep = match p.str("keep_access").unwrap_or("Edit") {
        "None" => None,
        other => Some(
            Level::from_permission(other).filter(|l| *l != Level::Manage).ok_or_else(|| Error::field("keep_access", "must be Edit, Comment, View or None"))?,
        ),
    };
    let pre = tree::open(tx, ctx, g, id, Level::View, false).await?;
    if pre.owner.as_deref() == Some(to.as_str()) {
        return Ok(pre.json(pre.level(g), false));
    }
    let Some(owner) = pre.owner.clone() else {
        return Err(Error::invalid("items in team folders belong to the team: move it into a personal space first"));
    };
    if pre.is_top() {
        return Err(Error::invalid("the top folder of a space cannot be given away"));
    }
    if !(g.admin || files::actor(ctx).as_deref() == Some(owner.as_str())) {
        return Err(Error::Forbidden("only the owner of an item, or a Drive administrator, can give it away".into()));
    }
    let (new_owner, _) =
        tree::user_by_email(tx, ctx.tenant, &to).await?.ok_or_else(|| Error::field("to", format!("{to} is not an active person of this workspace")))?;
    let space = match tree::space_of(tx, ctx.tenant, &to).await? {
        Some(s) => s,
        None => {
            let mut doc = Doc::new();
            doc.insert("owner".into(), json!(to));
            k.insert_tx(&elevated(ctx), tx, "DriveSpace", doc).await?;
            tree::space_of(tx, ctx.tenant, &to).await?.ok_or_else(|| Error::internal("a new space has no top folder"))?
        }
    };
    tree::lock_trees(tx, ctx.tenant, &[], &[pre.top(), space.root]).await?;
    let item = tree::open(tx, ctx, g, id, Level::View, true).await?;
    if item.owner.as_deref() != Some(owner.as_str()) {
        return Err(Error::Conflict("the item changed hands meanwhile; look again".into()));
    }
    let dest = tree::load_kind(tx, ctx.tenant, Kind::Folder, space.root, true).await?.ok_or_else(tree::missing)?;
    // Nobody is editing anything in it: a check-out of someone else's, or a live editor lock, would be pulled out from under them.
    let busy: Option<(String, Option<String>)> = sqlx::query_as(
        "select f.name, coalesce(f.locked_by, l.holder) from e_drive_file f \
         left join drive_wopi_lock l on l.tenant_id = f.tenant_id and l.file = f.id and l.expires_at > now() \
         where f.tenant_id = $1 and (f.id = $2 or f.ancestors ? $3) and ((f.locked_by is not null and f.locked_by <> $4) or l.file is not null) limit 1",
    )
    .bind(ctx.tenant)
    .bind(item.id)
    .bind(item.id.to_string())
    .bind(files::actor(ctx).unwrap_or_default())
    .fetch_optional(&mut **tx)
    .await?;
    if let Some((name, holder)) = busy {
        return Err(Error::Conflict(format!("'{name}' is open for editing by {}", holder.unwrap_or_else(|| "someone".into()))));
    }
    let name = tree::free_name(tx, ctx.tenant, Some(dest.id), &item.name, item.kind == Kind::Folder).await?;
    ops::relocate(k, ctx, tx, &item, &dest, &name).await?;
    if let Some(level) = keep {
        let (file, folder) = match item.kind {
            Kind::File => (Some(item.id), None),
            Kind::Folder => (None, Some(item.id)),
        };
        let existing: Option<Uuid> =
            sqlx::query_scalar("select id from e_drive_share where tenant_id = $1 and (file = $2 or folder = $2) and email = $3 for update")
                .bind(ctx.tenant)
                .bind(item.id)
                .bind(&owner)
                .fetch_optional(&mut **tx)
                .await?;
        let mut doc = Doc::new();
        for (key, v) in [("permission", json!(level.name())), ("level", json!(level.as_int())), ("expires_at", Value::Null), ("shared_by", json!(to))] {
            doc.insert(key.into(), v);
        }
        match existing {
            Some(share) => drop(k.update_tx(&elevated(ctx), tx, "DriveShare", share, doc, None).await?),
            None => {
                for (key, v) in
                    [("id", json!(Uuid::now_v7())), ("file", json!(file)), ("folder", json!(folder)), ("email", json!(owner)), ("role", Value::Null)]
                {
                    doc.insert(key.into(), v);
                }
                k.insert_tx(&elevated(ctx), tx, "DriveShare", doc).await?;
            }
        }
    }
    let moved = tree::load_kind(tx, ctx.tenant, item.kind, item.id, false).await?.ok_or_else(tree::missing)?;
    tree::log(tx, ctx, &moved, "Transfer", json!({"from": owner, "to": to, "keep_access": keep.map(Level::name)})).await?;
    let by = if ctx.full_name.trim().is_empty() { "Someone".to_string() } else { ctx.full_name.clone() };
    notify::send(tx, ctx.tenant, new_owner, &format!("{by} gave you \"{}\"", moved.name), None, Some(moved.kind.entity()), Some(moved.id)).await?;
    Ok(moved.json(keep.unwrap_or(Level::None), false))
}
