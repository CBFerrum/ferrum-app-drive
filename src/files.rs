//! File content: uploads (new files and versions), downloads, version history, check-out and
//! the stored objects behind them.
//!
//! Bytes live in the platform's file store (`Kernel::store_file`). An upload stores them first,
//! owned by no user (so nobody can delete them through the generic files API), then — in the
//! transaction that creates the version — attaches the platform file to its Drive file, so the
//! platform's own download and attachment endpoints apply Drive File's (administrator-only)
//! access rules. When that transaction fails the stored object is discarded again.

use crate::acl::{Grants, Level};
use crate::content;
use crate::ops::{Out, Params};
use crate::tree::{self, Item, Kind, Space};
use ferrum_domain::util::{elevated, sys};
use ferrum_kernel::{Ctx, Doc, Error, Kernel, Result, Tx};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use uuid::Uuid;

/// Largest content handed back inline by the `download` action (agents and the generic API).
const INLINE_DOWNLOAD: usize = 5 << 20;

/// What a new version is made of: its bytes, or a file the platform stored already (an upload in
/// parts), whose bytes stay where they are.
pub struct Content<'a> {
    pub name: String,
    pub data: &'a [u8],
    pub content_type: &'static str,
    pub sha256: String,
    size: i64,
}

impl<'a> Content<'a> {
    pub fn new(name: &str, data: &'a [u8]) -> Content<'a> {
        Content { name: name.to_string(), data, content_type: content::sniff(data, name), sha256: hex::encode(Sha256::digest(data)), size: data.len() as i64 }
    }
    /// A stored file's: its type from its name alone ([`content::by_name`]), its size and hash as
    /// the platform recorded them.
    pub fn stored(name: &str, size: i64, sha256: &str) -> Content<'static> {
        Content { name: name.to_string(), data: &[], content_type: content::by_name(name), sha256: sha256.to_string(), size }
    }
    fn size(&self) -> i64 {
        self.size
    }
}

/// What a save expects of its file: the editor lock its session holds (WOPI or browser editor)
/// and the version it was made from. While an editor session holds a file, saves that do not
/// hold its lock are refused ([`crate::office::hold`]).
#[derive(Clone, Copy, Default)]
pub struct Expect<'a> {
    pub lock: Option<&'a str>,
    pub base: Option<i64>,
}

/// Stores bytes as a platform file that belongs to nobody yet.
pub(crate) async fn put_object(k: &Kernel, ctx: &Ctx, c: &Content<'_>) -> Result<Uuid> {
    let stored = k.store_file(&sys(ctx), None, &c.name, c.content_type, c.data).await?;
    stored["id"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| Error::internal("the file store returned no id"))
}

/// Attaches a freshly stored object to its Drive file (inside the transaction creating the version).
pub(crate) async fn attach(tx: &mut Tx, tenant: Uuid, object: Uuid, file: Uuid) -> Result<()> {
    attach_to(tx, tenant, object, "DriveFile", file).await
}

/// Attaches a freshly stored object to a record of Drive's (a file, a template), so the platform's
/// file endpoints apply that entity's access rules to it.
pub(crate) async fn attach_to(tx: &mut Tx, tenant: Uuid, object: Uuid, entity: &str, record: Uuid) -> Result<()> {
    let n = sqlx::query("update file_object set entity = $4, record_id = $3 where tenant_id = $1 and id = $2 and entity is null and record_id is null")
        .bind(tenant)
        .bind(object)
        .bind(record)
        .bind(entity)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if n != 1 {
        return Err(Error::internal(format!("stored object {object} could not be attached")));
    }
    Ok(())
}

/// Removes an object that never became part of a file, record and bytes (best effort: a failure
/// is only logged — the object is attached to nothing and its id was never handed out).
pub async fn discard(k: &Kernel, ctx: &Ctx, object: Uuid) {
    if let Err(e) = k.remove_file(&sys(ctx), object).await {
        tracing::warn!(%object, "drive: could not discard an unused stored object: {e}");
    }
}

/// Deletes the platform file records of Drive files (`files`) or of single objects (`objects`)
/// in the caller's transaction, so nothing can read them once it commits; their bytes leave
/// storage after the commit (never if it rolls back).
pub async fn drop_objects(tx: &mut Tx, tenant: Uuid, files: &[Uuid], objects: &[Uuid]) -> Result<()> {
    let keys: Vec<String> = sqlx::query_scalar(
        "delete from file_object where tenant_id = $1 and entity = 'DriveFile' and (record_id = any($2) or id = any($3)) returning storage_key",
    )
    .bind(tenant)
    .bind(files)
    .bind(objects)
    .fetch_all(&mut **tx)
    .await?;
    ferrum_kernel::outbox::release_objects(tx, tenant, &keys).await
}

/// Checks size and quota before any bytes are stored, so refused uploads never reach storage.
async fn precheck(tx: &mut Tx, ctx: &Ctx, top: Uuid, bytes: i64) -> Result<()> {
    let s = tree::settings(tx, ctx.tenant).await?;
    if bytes > s.max_upload_bytes {
        return Err(Error::field("file", format!("files are limited to {} MB", s.max_upload_bytes >> 20)));
    }
    let payer = tree::payer(tx, ctx.tenant, top).await?;
    tree::room(tx, ctx.tenant, payer, bytes).await
}

/// How an upload treats a live file of the same name in the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnConflict {
    /// Keep both: the new file is called `name (2)`.
    KeepBoth,
    /// Add the upload as a new version of the existing file.
    Replace,
    Fail,
}

impl OnConflict {
    pub fn parse(s: Option<&str>) -> Result<OnConflict> {
        Ok(match s.unwrap_or("keep_both") {
            "keep_both" | "rename" => OnConflict::KeepBoth,
            "replace" | "version" => OnConflict::Replace,
            "fail" | "error" => OnConflict::Fail,
            _ => return Err(Error::field("on_conflict", "must be keep_both, replace or fail")),
        })
    }
}

/// Checks an upload into `folder` before any bytes are stored: the name, write access, the size
/// limit and the quota (and, with `Fail`, a clash). Returns the clean name.
pub async fn check_upload(tx: &mut Tx, ctx: &Ctx, g: &Grants, folder: Uuid, c: &Content<'_>, on: OnConflict) -> Result<String> {
    let name = content::clean_name(&c.name).map_err(|m| Error::field("name", m))?;
    let f = tree::open_kind(tx, ctx, g, Kind::Folder, folder, Level::Edit, false).await?;
    if on == OnConflict::Fail {
        tree::ensure_free(tx, ctx.tenant, Some(f.id), &name, None).await?;
    }
    precheck(tx, ctx, f.top(), c.size()).await?;
    Ok(name)
}

/// Stores the bytes of an upload; the Site does this holding no transaction.
pub async fn store(k: &Kernel, ctx: &Ctx, c: &Content<'_>) -> Result<Uuid> {
    put_object(k, ctx, c).await
}

/// Turns a stored object into a new file in `folder` (or, with `Replace`, a new version of the
/// same-named file), re-checking everything under the folder's lock.
#[allow(clippy::too_many_arguments)]
pub async fn commit_upload(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    g: &Grants,
    folder: Uuid,
    c: &Content<'_>,
    object: Uuid,
    on: OnConflict,
    comment: Option<&str>,
) -> Result<Value> {
    let name = content::clean_name(&c.name).map_err(|m| Error::field("name", m))?;
    let pre = tree::open_kind(tx, ctx, g, Kind::Folder, folder, Level::Edit, false).await?;
    tree::lock_trees(tx, ctx.tenant, &[pre.top()], &[]).await?;
    let f = tree::open_kind(tx, ctx, g, Kind::Folder, folder, Level::Edit, true).await?;
    let same: Option<Uuid> = sqlx::query_scalar("select id from e_drive_file where tenant_id = $1 and folder = $2 and not trashed and lower(name) = lower($3)")
        .bind(ctx.tenant)
        .bind(f.id)
        .bind(&name)
        .fetch_optional(&mut **tx)
        .await?;
    let name = match (on, same) {
        (OnConflict::Replace, Some(existing)) => {
            let file = tree::open_kind(tx, ctx, g, Kind::File, existing, Level::Edit, true).await?;
            crate::docs::refuse_replace(&file)?;
            let item = add_version(k, ctx, tx, &file, object, c, comment, false, Expect::default()).await?;
            return Ok(item.json(item.level(g), false));
        }
        (OnConflict::KeepBoth, _) => tree::free_name(tx, ctx.tenant, Some(f.id), &name, false).await?,
        _ => {
            tree::ensure_free(tx, ctx.tenant, Some(f.id), &name, None).await?;
            name
        }
    };
    let item = create_file(k, ctx, tx, &f, &name, object, c, comment).await?;
    Ok(item.json(item.level(g), false))
}

/// An upload in one transaction (actions): check, store, commit — or discard the stored bytes.
pub async fn upload(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, folder: Uuid, c: &Content<'_>, on: OnConflict, comment: Option<&str>) -> Result<Value> {
    check_upload(tx, ctx, g, folder, c, on).await?;
    let object = put_object(k, ctx, c).await?;
    let res = commit_upload(k, ctx, tx, g, folder, c, object, on, comment).await;
    if res.is_err() {
        discard(k, ctx, object).await;
    }
    res
}

/// Creates a file with its first version in folder `f` (locked by the caller), charging its payer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_file(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    f: &Item,
    name: &str,
    object: Uuid,
    c: &Content<'_>,
    comment: Option<&str>,
) -> Result<Item> {
    let payer = tree::payer(tx, ctx.tenant, f.top()).await?;
    tree::charge(tx, ctx.tenant, payer, c.size()).await?;
    let id = Uuid::now_v7();
    let mut doc = Doc::new();
    for (key, v) in [
        ("id", json!(id)),
        ("name", json!(name)),
        ("folder", json!(f.id)),
        ("root", json!(f.top())),
        ("ancestors", json!(f.child_ancestors())),
        ("owner", json!(f.owner)),
        ("file_type", json!(content::file_type(c.content_type))),
        ("content_type", json!(c.content_type)),
        ("size", json!(c.size())),
        ("sha256", json!(c.sha256)),
        ("version_no", json!(1)),
        ("modified_at", json!(crate::now())),
        ("modified_by", json!(actor(ctx))),
    ] {
        doc.insert(key.into(), v);
    }
    k.insert_tx(&elevated(ctx), tx, "DriveFile", doc).await?;
    let version = insert_version(k, ctx, tx, id, 1, object, c, comment).await?;
    if c.content_type == content::FDOC {
        crate::docs::index(tx, ctx.tenant, id, c.data).await?;
    }
    let mut v = Doc::new();
    v.insert("current_version".into(), json!(version));
    k.set_values_tx(ctx, tx, "DriveFile", id, v).await?;
    attach(tx, ctx.tenant, object, id).await?;
    // Its thumbnail and words are asked for in the same transaction (made by a job, outside it).
    crate::derive::for_version(tx, ctx.tenant, object, content::file_type(c.content_type), c.content_type).await?;
    let item = tree::load_kind(tx, ctx.tenant, Kind::File, id, false).await?.ok_or_else(|| Error::internal("file vanished"))?;
    tree::log(tx, ctx, &item, "Upload", json!({"version": 1, "size": c.size()})).await?;
    Ok(item)
}

#[allow(clippy::too_many_arguments)]
async fn insert_version(k: &Kernel, ctx: &Ctx, tx: &mut Tx, file: Uuid, no: i64, object: Uuid, c: &Content<'_>, comment: Option<&str>) -> Result<Uuid> {
    let id = Uuid::now_v7();
    let mut doc = Doc::new();
    for (key, v) in [
        ("id", json!(id)),
        ("file", json!(file)),
        ("version_no", json!(no)),
        ("stored_file", json!(object)),
        ("size", json!(c.size())),
        ("sha256", json!(c.sha256)),
        ("content_type", json!(c.content_type)),
        ("author", json!(actor(ctx))),
        ("comment", json!(comment.map(|s| s.chars().take(500).collect::<String>()))),
    ] {
        doc.insert(key.into(), v);
    }
    k.insert_tx(&elevated(ctx), tx, "DriveFileVersion", doc).await?;
    Ok(id)
}

/// The caller's email for `*_by` fields (empty for the engine).
pub fn actor(ctx: &Ctx) -> Option<String> {
    (!ctx.user.is_nil()).then(|| ctx.email.trim().to_lowercase())
}

/// Refuses changes to a file someone else has checked out.
pub fn check_lock(ctx: &Ctx, file: &Item) -> Result<()> {
    match &file.locked_by {
        Some(holder) if Some(holder.as_str()) != actor(ctx).as_deref() => {
            Err(Error::Conflict(format!("'{}' is checked out by {holder}; it can be changed after they check it in", file.name)))
        }
        _ => Ok(()),
    }
}

/// Adds a version to `file` (locked by the caller) and prunes old versions beyond the limit.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn add_version(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    file: &Item,
    object: Uuid,
    c: &Content<'_>,
    comment: Option<&str>,
    check_in: bool,
    expect: Expect<'_>,
) -> Result<Item> {
    check_lock(ctx, file)?;
    crate::office::hold(tx, ctx, file, expect.lock).await?;
    if let Some(base) = expect.base
        && base != file.version_no
    {
        return Err(Error::Conflict(format!(
            "'{}' changed since it was opened (version {base}, now {}): save a copy, or replace it",
            file.name, file.version_no
        )));
    }
    let payer = tree::payer(tx, ctx.tenant, file.top()).await?;
    tree::charge(tx, ctx.tenant, payer, c.size()).await?;
    let no = file.version_no + 1;
    let version = insert_version(k, ctx, tx, file.id, no, object, c, comment).await?;
    if c.content_type == content::FDOC {
        crate::docs::index(tx, ctx.tenant, file.id, c.data).await?;
    }
    let mut doc = Doc::new();
    for (key, v) in [
        ("file_type", json!(content::file_type(c.content_type))),
        ("content_type", json!(c.content_type)),
        ("size", json!(c.size())),
        ("sha256", json!(c.sha256)),
        ("version_no", json!(no)),
        ("current_version", json!(version)),
        ("modified_at", json!(crate::now())),
        ("modified_by", json!(actor(ctx))),
    ] {
        doc.insert(key.into(), v);
    }
    if check_in {
        doc.insert("locked_by".into(), Value::Null);
        doc.insert("locked_at".into(), Value::Null);
    }
    k.update_tx(&elevated(ctx), tx, "DriveFile", file.id, doc, None).await?;
    // Other apps hear of it (package.yaml, `events`), whoever made it: ids and facts only.
    let facts = json!({"file": file.id, "version_no": no, "sha256": c.sha256, "size": c.size(), "content_type": c.content_type,
                       "file_type": content::file_type(c.content_type)});
    ferrum_kernel::outbox::enqueue(tx, ctx.tenant, "drive.file_changed", Some("DriveFile"), Some(file.id), facts).await?;
    attach(tx, ctx.tenant, object, file.id).await?;
    crate::derive::for_version(tx, ctx.tenant, object, content::file_type(c.content_type), c.content_type).await?;
    let item = tree::load_kind(tx, ctx.tenant, Kind::File, file.id, false).await?.ok_or_else(|| Error::internal("file vanished"))?;
    tree::log(tx, ctx, &item, if check_in { "Check In" } else { "New Version" }, json!({"version": no, "size": c.size()})).await?;
    prune(tx, ctx, &item).await?;
    Ok(item)
}

/// The most versions of one file that may be kept for good.
pub const MAX_KEPT: usize = 25;

/// Which versions go when a file holds more than `keep` of them: `versions` is `(version_no, kept)`,
/// any order. The newest `keep` versions that are not kept stay (so does every kept version, which
/// does not count towards `keep`); the older ones go. `keep` of 0 keeps everything. The newest
/// version always stays.
pub fn prunable(versions: &[(i64, bool)], keep: i64) -> Vec<i64> {
    if keep <= 0 {
        return Vec::new();
    }
    let mut loose: Vec<i64> = versions.iter().filter(|v| !v.1).map(|v| v.0).collect();
    loose.sort_unstable_by(|a, b| b.cmp(a));
    let newest = versions.iter().map(|v| v.0).max();
    loose.into_iter().skip(keep as usize).filter(|n| Some(*n) != newest).collect()
}

/// Removes the oldest versions beyond the workspace's limit (never the current one, never one kept for good) and refunds them.
async fn prune(tx: &mut Tx, ctx: &Ctx, file: &Item) -> Result<()> {
    let keep = tree::settings(tx, ctx.tenant).await?.max_versions;
    if keep == 0 {
        return Ok(());
    }
    // A file under a legal hold keeps every version; a retention policy keeps each one for its minimum.
    if crate::custody::is_held(tx, ctx.tenant, file).await? {
        return Ok(());
    }
    let floor = chrono::Utc::now() - chrono::Duration::days(crate::custody::keep_days(tx, ctx.tenant, file).await?.into());
    let all: Vec<(Uuid, i64, Option<String>, Option<i64>, bool, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "select id, version_no, stored_file, size, coalesce(kept, false), created_at from e_drive_file_version where tenant_id = $1 and file = $2",
    )
    .bind(ctx.tenant)
    .bind(file.id)
    .fetch_all(&mut **tx)
    .await?;
    let gone: HashSet<i64> = prunable(&all.iter().map(|v| (v.1, v.4)).collect::<Vec<_>>(), keep).into_iter().collect();
    // Within a policy's minimum a version stays (counted as kept: it does not make room for others to go).
    let gone: HashSet<i64> = gone.into_iter().filter(|no| all.iter().any(|v| v.1 == *no && v.5 < floor)).collect();
    let old: Vec<_> = all.into_iter().filter(|v| gone.contains(&v.1)).collect();
    if old.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = old.iter().map(|o| o.0).collect();
    let objects: Vec<Uuid> = old.iter().filter_map(|o| o.2.as_deref().and_then(|s| s.parse().ok())).collect();
    let bytes: i64 = old.iter().map(|o| o.3.unwrap_or(0)).sum();
    // What was made of the pruned versions goes with them (the derivative rows go with their source file's record).
    let made: Vec<Uuid> = sqlx::query_scalar("select result_file from drive_derivative where tenant_id = $1 and source = any($2) and result_file is not null")
        .bind(ctx.tenant)
        .bind(&objects)
        .fetch_all(&mut **tx)
        .await?;
    sqlx::query("delete from e_drive_file_version where tenant_id = $1 and id = any($2)").bind(ctx.tenant).bind(&ids).execute(&mut **tx).await?;
    drop_objects(tx, ctx.tenant, &[], &[objects.as_slice(), made.as_slice()].concat()).await?;
    let payer = tree::payer(tx, ctx.tenant, file.top()).await?;
    tree::charge(tx, ctx.tenant, payer, -bytes).await
}

/// `keep_version`: names a version (`label`, at most 80 characters; empty clears it) and/or keeps it
/// for good (`kept`), so that making room for newer versions never removes it. Edit access; a
/// file may have at most [`MAX_KEPT`] versions kept.
pub async fn keep_version(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, p: &Params<'_>) -> Out {
    let file = p.req_uuid("file")?;
    let no = p.int("version")?.ok_or_else(|| Error::field("version", "is required"))?;
    let f = tree::open_kind(tx, ctx, g, Kind::File, file, Level::Edit, true).await?;
    if crate::docs::is_live(&f) {
        return Err(Error::invalid(format!("'{}' is edited live: its versions are kept by the editor, not by Drive's limit", f.name)));
    }
    let row: Option<(Uuid, bool)> =
        sqlx::query_as("select id, coalesce(kept, false) from e_drive_file_version where tenant_id = $1 and file = $2 and version_no = $3")
            .bind(ctx.tenant)
            .bind(f.id)
            .bind(no)
            .fetch_optional(&mut **tx)
            .await?;
    let (id, was) = row.ok_or_else(|| Error::NotFound(format!("version {no}")))?;
    let mut doc = Doc::new();
    if p.0.get("kept").is_some() {
        let kept = p.flag("kept");
        if kept && !was {
            let n: i64 = sqlx::query_scalar("select count(*) from e_drive_file_version where tenant_id = $1 and file = $2 and coalesce(kept, false)")
                .bind(ctx.tenant)
                .bind(f.id)
                .fetch_one(&mut **tx)
                .await?;
            if n as usize >= MAX_KEPT {
                return Err(Error::invalid(format!("a file can have at most {MAX_KEPT} versions kept for good: let one go first")));
            }
        }
        doc.insert("kept".into(), json!(kept));
    }
    if let Some(label) = p.0.get("label").and_then(Value::as_str) {
        let label = label.trim();
        if label.chars().count() > 80 {
            return Err(Error::field("label", "can be at most 80 characters"));
        }
        doc.insert("label".into(), if label.is_empty() { Value::Null } else { json!(label) });
    }
    if doc.is_empty() {
        return Err(Error::invalid("say what to change: kept and/or label"));
    }
    k.update_tx(&elevated(ctx), tx, "DriveFileVersion", id, doc, None).await?;
    tree::log(tx, ctx, &f, "Keep Version", json!({"version": no, "kept": p.0.get("kept").map(|_| p.flag("kept")), "label": p.str("label")})).await?;
    Ok(json!({"file": f.id, "version": no, "kept": p.0.get("kept").map(|_| p.flag("kept")).unwrap_or(was), "label": p.str("label")}))
}

/// Checks a new version of `file` before any bytes are stored (for check-in: the file must be
/// checked out, by the caller).
pub async fn check_version(tx: &mut Tx, ctx: &Ctx, g: &Grants, file: Uuid, c: &Content<'_>, check_in: bool, expect: Expect<'_>) -> Result<()> {
    let f = tree::open_kind(tx, ctx, g, Kind::File, file, Level::Edit, false).await?;
    crate::docs::refuse_replace(&f)?;
    check_lock(ctx, &f)?;
    crate::office::check_editor_lock(tx, ctx.tenant, &f, expect.lock).await?;
    if check_in && f.locked_by.is_none() {
        return Err(Error::invalid(format!("'{}' is not checked out", f.name)));
    }
    precheck(tx, ctx, f.top(), c.size()).await
}

/// Turns a stored object into the newest version of `file`, re-checked under the file's lock.
#[allow(clippy::too_many_arguments)]
pub async fn commit_version(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    g: &Grants,
    file: Uuid,
    c: &Content<'_>,
    object: Uuid,
    comment: Option<&str>,
    check_in: bool,
    expect: Expect<'_>,
) -> Result<Value> {
    let pre = tree::open_kind(tx, ctx, g, Kind::File, file, Level::Edit, false).await?;
    tree::lock_trees(tx, ctx.tenant, &[pre.top()], &[]).await?;
    let f = tree::open_kind(tx, ctx, g, Kind::File, file, Level::Edit, true).await?;
    if check_in && f.locked_by.is_none() {
        return Err(Error::invalid(format!("'{}' is not checked out", f.name)));
    }
    let item = add_version(k, ctx, tx, &f, object, c, comment, check_in, expect).await?;
    Ok(item.json(item.level(g), false))
}

/// A new version in one transaction (actions): check, store, commit — or discard the stored bytes.
pub async fn upload_version(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    g: &Grants,
    file: Uuid,
    c: &Content<'_>,
    comment: Option<&str>,
    check_in: bool,
    expect: Expect<'_>,
) -> Result<Value> {
    check_version(tx, ctx, g, file, c, check_in, expect).await?;
    let object = put_object(k, ctx, c).await?;
    let res = commit_version(k, ctx, tx, g, file, c, object, comment, check_in, expect).await;
    if res.is_err() {
        discard(k, ctx, object).await;
    }
    res
}

/// One version's stored object: `(object, version_no, size, sha256, content_type)`.
pub(crate) async fn version(tx: &mut Tx, tenant: Uuid, file: &Item, no: Option<i64>) -> Result<(Uuid, i64, i64, Option<String>, Option<String>)> {
    let no = no.unwrap_or(file.version_no);
    let row: Option<(Option<String>, Option<i64>, Option<String>, Option<String>)> =
        sqlx::query_as("select stored_file, size, sha256, content_type from e_drive_file_version where tenant_id = $1 and file = $2 and version_no = $3")
            .bind(tenant)
            .bind(file.id)
            .bind(no)
            .fetch_optional(&mut **tx)
            .await?;
    let (object, size, sha, ctype) = row.ok_or_else(|| Error::NotFound(format!("version {no}")))?;
    let object = object.and_then(|o| o.parse().ok()).ok_or_else(|| Error::Unavailable(format!("version {no} has no stored content")))?;
    Ok((object, no, size.unwrap_or(0), sha, ctype))
}

/// What a download serves.
pub struct Download {
    pub file: Item,
    pub content_type: String,
    pub version: i64,
    pub object: Uuid,
    pub sha256: Option<String>,
}

/// Authorises a download of a file version; the caller reads the bytes, then [`logged`]s it.
pub async fn prepare_download(tx: &mut Tx, ctx: &Ctx, g: &Grants, file: Uuid, no: Option<i64>) -> Result<Download> {
    let f = tree::open_kind(tx, ctx, g, Kind::File, file, Level::View, false).await?;
    let (object, no, _, sha, ctype) = version(tx, ctx.tenant, &f, no).await?;
    // A version the malware scanner found harmful is held back from every reader, and with it everything made of it
    // (thumbnail, preview, pictures): they all come through here.
    let infected: Option<Option<String>> =
        sqlx::query_scalar("select scan_finding from file_object where tenant_id = $1 and id = $2 and scan_status = 'infected'")
            .bind(ctx.tenant)
            .bind(object)
            .fetch_optional(&mut **tx)
            .await?;
    if let Some(finding) = infected {
        return Err(ferrum_kernel::scan::quarantined(&f.name, finding.as_deref()));
    }
    Ok(Download { file: f, content_type: ctype.unwrap_or_else(|| "application/octet-stream".into()), version: no, object, sha256: sha })
}

/// Records a completed download in the activity log.
pub async fn logged(tx: &mut Tx, ctx: &Ctx, d: &Download) -> Result<()> {
    tree::log(tx, ctx, &d.file, "Download", json!({"version": d.version})).await
}

/// What a request for a file's bytes puts in the activity log: nothing for a card's thumbnail
/// (`thumb=1`) or for the later parts of a file a player or viewer asks for one range at a time,
/// a view for a file shown in place (`inline=1`), a download otherwise. (A page of thumbnails
/// must not write a line for each picture.)
pub fn access_log(thumb: bool, inline: bool, range: Option<&str>) -> Option<&'static str> {
    let later_part = range.is_some_and(|r| !r.trim().starts_with("bytes=0-"));
    if thumb || later_part {
        None
    } else if inline {
        Some("View")
    } else {
        Some("Download")
    }
}

/// The bytes of a stored object.
pub async fn read(k: &Kernel, ctx: &Ctx, object: Uuid) -> Result<Vec<u8>> {
    Ok(k.read_file(&sys(ctx), object).await?.2)
}

/// `download` action: the content inline (base64, and as text for text files) up to 5 MB.
pub async fn download(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, p: &Params<'_>) -> Out {
    let file = p.req_uuid("file")?;
    let d = prepare_download(tx, ctx, g, file, p.int("version")?).await?;
    let size: Option<i64> = sqlx::query_scalar("select size from e_drive_file_version where tenant_id = $1 and file = $2 and version_no = $3")
        .bind(ctx.tenant)
        .bind(file)
        .bind(d.version)
        .fetch_one(&mut **tx)
        .await?;
    if size.unwrap_or(0) > INLINE_DOWNLOAD as i64 {
        return Err(Error::invalid(format!(
            "'{}' is larger than 5 MB: download it from GET /api/app/drive/files/{file}/content?version={}",
            d.file.name, d.version
        )));
    }
    let live = crate::docs::is_live(&d.file);
    let data = if live && p.int("version")?.is_none() { crate::docs::current(k, ctx, tx, &d.file).await? } else { read(k, ctx, d.object).await? };
    logged(tx, ctx, &d).await?;
    use base64::Engine as _;
    let text = if live {
        Some(ferrum_kernel::coedit::plain_text(&ferrum_kernel::coedit::decode(&data)))
    } else if content::is_textual(&d.content_type) {
        String::from_utf8(data.clone()).ok()
    } else {
        None
    };
    Ok(json!({"file": file, "name": d.file.name, "version": d.version, "content_type": d.content_type, "size": data.len(), "sha256": d.sha256,
              "content_base64": base64::engine::general_purpose::STANDARD.encode(&data), "text": text}))
}

/// `list_versions`: newest first.
pub async fn list_versions(tx: &mut Tx, ctx: &Ctx, g: &Grants, p: &Params<'_>) -> Out {
    let f = tree::open_kind(tx, ctx, g, Kind::File, p.req_uuid("file")?, Level::View, false).await?;
    let rows: Vec<(
        Uuid,
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        chrono::DateTime<chrono::Utc>,
        bool,
        Option<String>,
    )> = sqlx::query_as(
        "select id, version_no, size, sha256, content_type, author, comment, created_at, coalesce(kept, false), label from e_drive_file_version \
         where tenant_id = $1 and file = $2 order by version_no desc",
    )
    .bind(ctx.tenant)
    .bind(f.id)
    .fetch_all(&mut **tx)
    .await?;
    let versions: Vec<Value> = rows
        .into_iter()
        .map(|(id, no, size, sha, ctype, author, comment, at, kept, label)| {
            json!({"id": id, "version": no, "size": size.unwrap_or(0), "sha256": sha, "content_type": ctype, "author": author, "comment": comment,
                   "created_at": at, "current": no == f.version_no, "kept": kept, "label": label})
        })
        .collect();
    // For a live document: the last change of its editors this list is as of (a restore in place names it, and is refused if
    // someone typed since); null for any other file.
    let live_seen = if crate::docs::is_live(&f) {
        Some(ferrum_kernel::coedit::load(tx, ctx.tenant, crate::docs::PACKAGE, f.id).await?.map(|l| l.seen).unwrap_or(0))
    } else {
        None
    };
    Ok(json!({"file": f.id, "name": f.name, "versions": versions, "live_seen": live_seen}))
}

/// `restore_version`: the old content becomes the newest version (history is never rewritten). A document edited live
/// comes back as a copy beside it, or, with `in_place`, as the document's own text for everyone who has it open (the
/// text as it was is kept as a version first).
pub async fn restore_version(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, p: &Params<'_>) -> Out {
    let file = p.req_uuid("file")?;
    let no = p.int("version")?.ok_or_else(|| Error::field("version", "is required"))?;
    let f = tree::open_kind(tx, ctx, g, Kind::File, file, Level::Edit, false).await?;
    check_lock(ctx, &f)?;
    let in_place = p.flag("in_place");
    if crate::docs::is_live(&f) {
        if in_place {
            return crate::docs::restore_in_place(k, ctx, tx, &f, no, p.int("seen")?).await;
        }
        return crate::docs::restore_as_copy(k, ctx, tx, g, &f, no).await;
    }
    if in_place {
        return Err(Error::field("in_place", "is for documents edited live; an ordinary file's version is restored over it already"));
    }
    if no == f.version_no {
        return Err(Error::invalid(format!("version {no} is already the current version")));
    }
    let (object, no, _, _, _) = version(tx, ctx.tenant, &f, Some(no)).await?;
    let data = read(k, ctx, object).await?;
    let c = Content::new(&f.name, &data);
    let comment = format!("Restored from version {no}");
    let out = upload_version(k, ctx, tx, g, file, &c, Some(&comment), false, Expect::default()).await?;
    let item = tree::load_kind(tx, ctx.tenant, Kind::File, file, false).await?.ok_or_else(tree::missing)?;
    tree::log(tx, ctx, &item, "Restore Version", json!({"from": no, "version": item.version_no})).await?;
    Ok(out)
}

/// `check_out`: reserves the file for the caller; others cannot change it until it is checked in.
pub async fn check_out(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, p: &Params<'_>) -> Out {
    let f = tree::open_kind(tx, ctx, g, Kind::File, p.req_uuid("file")?, Level::Edit, true).await?;
    if crate::docs::is_live(&f) {
        return Err(Error::invalid(format!("'{}' is edited live: everyone with access edits it together", f.name)));
    }
    check_lock(ctx, &f)?;
    if f.locked_by.is_none() {
        let mut doc = Doc::new();
        doc.insert("locked_by".into(), json!(actor(ctx)));
        doc.insert("locked_at".into(), json!(crate::now()));
        k.update_tx(&elevated(ctx), tx, "DriveFile", f.id, doc, None).await?;
        tree::log(tx, ctx, &f, "Check Out", json!({})).await?;
    }
    let item = tree::load_kind(tx, ctx.tenant, Kind::File, f.id, false).await?.ok_or_else(tree::missing)?;
    Ok(item.json(item.level(g), false))
}

/// `check_in` without new content: releases the file. Its holder may always; someone with Manage
/// access may break another person's check-out with `force`.
pub async fn check_in(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, p: &Params<'_>) -> Out {
    let file = p.req_uuid("file")?;
    if let Some(c) = p.content()? {
        let f = tree::open_kind(tx, ctx, g, Kind::File, file, Level::Edit, false).await?;
        let c = Content::new(&f.name, &c);
        return upload_version(k, ctx, tx, g, file, &c, p.str("comment"), true, Expect::default()).await;
    }
    let f = tree::open_kind(tx, ctx, g, Kind::File, file, Level::View, true).await?;
    let Some(holder) = f.locked_by.clone() else { return Err(Error::invalid(format!("'{}' is not checked out", f.name))) };
    let mine = Some(holder.as_str()) == actor(ctx).as_deref();
    let forced = p.flag("force") && f.level(g) >= Level::Manage;
    if !(mine || forced) {
        return Err(Error::Conflict(format!("'{}' is checked out by {holder}; only they, or someone with Manage access using force, can check it in", f.name)));
    }
    if mine && f.level(g) < Level::Edit {
        return Err(Error::Forbidden("this needs Edit access".into()));
    }
    let mut doc = Doc::new();
    doc.insert("locked_by".into(), Value::Null);
    doc.insert("locked_at".into(), Value::Null);
    k.update_tx(&elevated(ctx), tx, "DriveFile", f.id, doc, None).await?;
    tree::log(tx, ctx, &f, "Check In", json!({"forced_from": if mine { None } else { Some(holder) }})).await?;
    let item = tree::load_kind(tx, ctx.tenant, Kind::File, f.id, false).await?.ok_or_else(tree::missing)?;
    Ok(item.json(item.level(g), false))
}

/// `adopt` action: a file the caller stored in the platform's file storage (an upload in parts, theirs and tied to
/// nothing yet) becomes a Drive file in `folder` (their top folder by default), or with `replace` a new version of the
/// same-named one; the name, Edit on the folder, the size limit and the quota are checked as for an upload. Its bytes
/// stay where they are.
pub async fn adopt(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, space: &Space, p: &Params<'_>) -> Out {
    let object = p.req_uuid("file")?;
    let folder = p.uuid("folder")?.unwrap_or(space.root);
    let on = OnConflict::parse(p.str("on_conflict"))?;
    let row: Option<(i64, String)> = sqlx::query_as(
        "select size_bytes, sha256 from file_object where tenant_id = $1 and id = $2 and created_by = $3 \
         and entity is null and record_id is null and not is_public",
    )
    .bind(ctx.tenant)
    .bind(object)
    .bind(ctx.user)
    .fetch_optional(&mut **tx)
    .await?;
    let (size, sha256) = row.ok_or_else(|| Error::NotFound("stored file".into()))?;
    let c = Content::stored(p.req("name")?, size, &sha256);
    if c.content_type == content::FDOC {
        return Err(Error::field("name", "a live document is uploaded whole, not adopted"));
    }
    check_upload(tx, ctx, g, folder, &c, on).await?;
    commit_upload(k, ctx, tx, g, folder, &c, object, on, p.str("comment")).await
}

/// `upload` action: a new file from `content_base64` or `text`.
pub async fn upload_action(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, space: &Space, p: &Params<'_>) -> Out {
    let name = p.req("name")?;
    let data = p.content()?.ok_or_else(|| Error::field("content_base64", "send the file as content_base64 or text"))?;
    let c = Content::new(name, &data);
    let folder = p.uuid("folder")?.unwrap_or(space.root);
    upload(k, ctx, tx, g, folder, &c, OnConflict::parse(p.str("on_conflict"))?, p.str("comment")).await
}

/// `upload_version` action.
pub async fn upload_version_action(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, p: &Params<'_>) -> Out {
    let file = p.req_uuid("file")?;
    let data = p.content()?.ok_or_else(|| Error::field("content_base64", "send the file as content_base64 or text"))?;
    let f = tree::open_kind(tx, ctx, g, Kind::File, file, Level::Edit, false).await?;
    let c = Content::new(&f.name, &data);
    upload_version(k, ctx, tx, g, file, &c, p.str("comment"), false, Expect::default()).await
}

/// Copies a file's current content into a new file in `dest` (locked by the caller).
pub async fn copy_file(k: &Kernel, ctx: &Ctx, tx: &mut Tx, src: &Item, dest: &Item, name: &str, objects: &mut Vec<Uuid>) -> Result<Item> {
    // A live document is copied as its editors left it, not as last saved.
    let data = if crate::docs::is_live(src) {
        crate::docs::current(k, ctx, tx, src).await?
    } else {
        let (object, _, _, _, _) = version(tx, ctx.tenant, src, None).await?;
        read(k, ctx, object).await?
    };
    let c = Content::new(name, &data);
    let copy = put_object(k, ctx, &c).await?;
    objects.push(copy);
    let item = create_file(k, ctx, tx, dest, name, copy, &c, Some(&format!("Copied from {}", src.name))).await?;
    // A copy of a document shows the same images: copies of them, its own.
    if crate::docs::is_live(src) {
        crate::images::copy(k, ctx, tx, src.id, &item, objects).await?;
    }
    Ok(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(list: &[(i64, bool)]) -> Vec<(i64, bool)> {
        list.to_vec()
    }

    #[test]
    fn the_oldest_versions_go_beyond_the_limit() {
        let all: Vec<(i64, bool)> = (1..=5).map(|n| (n, false)).collect();
        let mut gone = prunable(&all, 3);
        gone.sort();
        assert_eq!(gone, [1, 2]);
        assert!(prunable(&all, 5).is_empty() && prunable(&all, 9).is_empty());
        assert!(prunable(&all, 0).is_empty(), "0 keeps everything");
    }

    #[test]
    fn a_version_kept_for_good_never_goes_and_does_not_count_against_the_limit() {
        // 1 and 2 are kept; of the others only the newest 2 stay.
        let all = v(&[(1, true), (2, true), (3, false), (4, false), (5, false), (6, false)]);
        let mut gone = prunable(&all, 2);
        gone.sort();
        assert_eq!(gone, [3, 4]);
        assert!(prunable(&v(&[(1, true), (2, true), (3, true)]), 1).is_empty());
    }

    #[test]
    fn showing_a_file_is_logged_as_a_view_and_a_thumbnail_not_at_all() {
        assert_eq!(access_log(false, false, None), Some("Download"));
        assert_eq!(access_log(false, true, None), Some("View"));
        assert_eq!(access_log(true, true, None), None);
        // A player asking for parts: the first is the view, the rest are not lines of their own.
        assert_eq!(access_log(false, true, Some("bytes=0-1023")), Some("View"));
        assert_eq!(access_log(false, true, Some("bytes=4096-")), None);
        assert_eq!(access_log(false, false, Some(" bytes=100-200")), None);
    }

    #[test]
    fn the_newest_version_always_stays() {
        // Whatever the order they come in, and when it is the only one not kept.
        assert_eq!(prunable(&v(&[(4, false), (3, true), (2, true), (1, true)]), 1), Vec::<i64>::new());
        let shuffled = v(&[(2, false), (5, false), (1, false), (4, false), (3, false)]);
        let mut gone = prunable(&shuffled, 1);
        gone.sort();
        assert_eq!(gone, [1, 2, 3, 4]);
    }
}
