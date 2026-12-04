//! `DriveDerivativeRequest`: how people, agents and other apps ask Drive to make something from a stored file (design
//! S7, 2.4, flows F1 and delivery). A request is created in the caller's transaction (nothing outside is called); its
//! derivative is shared with every equal ask; it is told once, with an event, when the derivative is final.

use super::{Derivative, Kind, Source, ensure, images, queue, source};
use crate::acl::{Grants, Level};
use crate::tree;
use async_trait::async_trait;
use ferrum_domain::util::{id, s};
use ferrum_kernel::outbox::{self, Source as Origin};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use serde_json::{Value, json};
use uuid::Uuid;

/// A result over this is not copied for another record.
const MOST_COPIED: i64 = 256 << 20;

/// The request's state for a derivative's.
fn request_state(derivative: &str) -> &'static str {
    match derivative {
        "done" => "Done",
        "failed" => "Failed",
        _ => "Skipped",
    }
}

/// Whether `kind` is made from a file of this type (design 2.4's table).
fn made_from(kind: Kind, src: &Source) -> bool {
    let ct = src.content_type.as_str();
    let (image, pdf, video) = (ct.starts_with("image/"), ct == "application/pdf", ct.starts_with("video/"));
    let office = super::is_office(ct);
    match kind {
        Kind::Text => pdf || office || ct.starts_with("text/") || ct == "application/json",
        Kind::Thumbnail | Kind::Preview => image || pdf || office || video,
        Kind::Pdf => office || ct == "application/rtf" || ct == "text/plain",
        Kind::Image => image,
        Kind::Poster | Kind::WebVideo => video,
        Kind::Subtitles => video || src.name.to_lowercase().ends_with(".srt"),
        Kind::Ocr => pdf,
    }
}

/// A subtitles spec: `{track: 0..15}` or none (the first track).
fn subtitles_spec(spec: &Value) -> std::result::Result<Value, String> {
    let track = match spec {
        Value::Null => 0,
        Value::Object(o) if o.is_empty() => 0,
        Value::Object(o) if o.len() == 1 => o.get("track").and_then(Value::as_i64).filter(|t| (0..=15).contains(t)).ok_or("track is 0 to 15")?,
        _ => return Err("subtitles are asked for with a track, 0 to 15".into()),
    };
    Ok(json!({"track": track}))
}

pub struct RequestHook;

#[async_trait]
impl DocHook for RequestHook {
    fn name(&self) -> &'static str {
        "drive.derivative_request"
    }

    /// F1, steps 1 to 5: what is asked is valid, the caller may ask it, and what it is tied to is set.
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let tenant = hc.ctx.tenant;
        let source_id: Uuid = s(doc, "source").and_then(|v| v.parse().ok()).ok_or_else(|| Error::field("source", "must be the id of a stored file"))?;
        let kind = s(doc, "kind").and_then(Kind::parse).ok_or_else(|| Error::field("kind", "is not something Drive makes"))?;
        let asked = doc.get("spec").cloned().unwrap_or(Value::Null);
        // The person this is asked for, if any: the caller, or whom the system acts for (an agent, a configured action).
        let person = if !hc.ctx.is_system {
            Some(hc.ctx.clone())
        } else if !hc.ctx.user.is_nil() {
            let zone = hc.ctx.zone.as_deref().and_then(|z| z.name());
            Some(hc.kernel.load_ctx_in(tenant, hc.ctx.user, zone, hc.ctx.request_id.clone()).await?)
        } else {
            None
        };
        let canonical = match kind {
            Kind::Image => images::resolve(hc.tx, tenant, &asked, person.is_none()).await.map_err(|e| Error::field("spec", e))?,
            Kind::Subtitles => subtitles_spec(&asked).map_err(|e| Error::field("spec", e))?,
            _ if asked.is_null() || asked.as_object().is_some_and(|o| o.is_empty()) => json!({}),
            _ => return Err(Error::field("spec", format!("{} takes none", kind.name()))),
        };
        let src = source(hc.tx, tenant, source_id).await?.ok_or_else(|| Error::NotFound("file".into()))?;
        if src.scan_status == "infected" {
            return Err(Error::invalid("the file is held back by the malware scanner"));
        }
        // Who may ask: a person, for a file they may read (a Drive file by Drive's own sharing); an app, as the system.
        let (for_entity, for_record) = match &person {
            Some(p) => {
                match (src.entity.as_deref(), src.record) {
                    (Some("DriveFile"), Some(file)) => {
                        let g = Grants::load(hc.tx, p).await?;
                        tree::open_kind(hc.tx, p, &g, tree::Kind::File, file, Level::View, false).await.map_err(|_| Error::NotFound("file".into()))?;
                    }
                    _ => {
                        hc.kernel.file_info(p, source_id).await.map_err(|_| Error::NotFound("file".into()))?;
                    }
                }
                (src.entity.clone(), src.record)
            }
            None => match (s(doc, "for_entity"), id(doc, "for_record")) {
                (Some(e), Some(r)) => {
                    hc.kernel.get_tx(hc.ctx, hc.tx, e, r, false).await.map_err(|_| Error::field("for_record", "is not a record of this workspace"))?;
                    (Some(e.to_string()), Some(r))
                }
                _ => (src.entity.clone(), src.record),
            },
        };
        if for_entity.is_none() || for_record.is_none() {
            return Err(Error::invalid("tie the file to a record first: a result is read by whoever may read the record it is tied to"));
        }
        if !made_from(kind, &src) {
            return Err(Error::field("kind", format!("{} is not made from {} files", kind.name(), crate::content::file_type(&src.content_type))));
        }
        super::too_many(hc.tx, tenant).await?;
        doc.insert("spec".into(), canonical);
        doc.insert("for_entity".into(), json!(for_entity));
        doc.insert("for_record".into(), json!(for_record));
        doc.insert("requested_by".into(), json!(person.as_ref().map(|p| p.email.trim().to_lowercase())));
        doc.insert("state".into(), json!("Queued"));
        Ok(())
    }

    /// A request is made once and then only told: nothing changes it.
    async fn validate_change(&self, _hc: &mut HookCtx<'_>, old: Option<&Doc>, _doc: &Doc) -> Result<()> {
        if old.is_some() {
            return Err(Error::Forbidden("a request for a result is not changed: make another".into()));
        }
        Ok(())
    }

    /// F1, step 6: the derivative, made or shared; a final one answers the request at once, in this transaction.
    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        if old.is_some() {
            return Ok(());
        }
        let tenant = hc.ctx.tenant;
        let request = id(doc, "id").ok_or_else(|| Error::internal("a request without an id"))?;
        let source_id = s(doc, "source").and_then(|v| v.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("a request without its file"))?;
        let kind = s(doc, "kind").and_then(Kind::parse).ok_or_else(|| Error::internal("a request without its kind"))?;
        let spec = doc.get("spec").cloned().unwrap_or_else(|| json!({}));
        let focal = if kind == Kind::Image { images::focal_tx(hc.tx, tenant, source_id).await? } else { None };
        let d = ensure(hc.tx, tenant, source_id, kind, &spec, focal, false).await?;
        let link: Doc = [("derivative".to_string(), json!(d.id.to_string()))].into_iter().collect();
        hc.kernel.set_values_tx(hc.ctx, hc.tx, "DriveDerivativeRequest", request, link).await?;
        if d.is_final() {
            let src = source(hc.tx, tenant, source_id).await?.ok_or_else(|| Error::NotFound("file".into()))?;
            let same = (src.entity.as_deref(), src.record) == (s(doc, "for_entity"), id(doc, "for_record"));
            if same || d.result_file.is_none() {
                finish(hc.kernel, hc.ctx, hc.tx, request, &d, d.result_file).await?;
            } else {
                // A copy tied to the other record is made outside this transaction, by the job's first step.
                queue(hc.tx, tenant, d.id).await?;
            }
        }
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        let tenant = hc.ctx.tenant;
        let request = id(doc, "id").ok_or_else(|| Error::internal("a request without an id"))?;
        let derivative: Option<Uuid> = s(doc, "derivative").and_then(|v| v.parse().ok());
        match name {
            "result" => {
                let state = s(doc, "state").unwrap_or("Queued").to_string();
                let row: Option<(Option<Uuid>, Value, Option<String>)> = match derivative {
                    Some(d) => {
                        sqlx::query_as("select result_file, facts, note from drive_derivative where tenant_id = $1 and id = $2")
                            .bind(tenant)
                            .bind(d)
                            .fetch_optional(&mut **hc.tx)
                            .await?
                    }
                    None => None,
                };
                let (file, facts, note) = row.unwrap_or((None, json!({}), None));
                let words: Option<String> = match derivative {
                    Some(d) => {
                        sqlx::query_scalar("select words from drive_derived_text where tenant_id = $1 and derivative = $2")
                            .bind(tenant)
                            .bind(d)
                            .fetch_optional(&mut **hc.tx)
                            .await?
                    }
                    None => None,
                };
                // What the request itself holds wins: a copy for another record is its own file.
                let file = id(doc, "result_file").or(file);
                // A source the scanner has since found harmful gives nothing of itself: no file, no words.
                let infected: bool = match id(doc, "source") {
                    Some(src) => {
                        sqlx::query_scalar("select exists (select 1 from file_object where tenant_id = $1 and id = $2 and scan_status = 'infected')")
                            .bind(tenant)
                            .bind(src)
                            .fetch_one(&mut **hc.tx)
                            .await?
                    }
                    None => false,
                };
                if infected {
                    return Ok(Some(json!({"state": state, "file": null, "text": null, "truncated": false,
                        "note": "the file is held back by the malware scanner", "facts": {}})));
                }
                let truncated = words.as_ref().is_some_and(|w| w.chars().count() >= super::MAX_WORDS);
                Ok(Some(
                    json!({"state": state, "file": file, "text": words, "truncated": truncated, "note": s(doc, "note").map(str::to_string).or(note), "facts": facts}),
                ))
            }
            "rerun" => {
                if !Grants::load(hc.tx, hc.ctx).await?.admin {
                    return Err(Error::Forbidden("only a Drive administrator may make a result again".into()));
                }
                let d = derivative.ok_or_else(|| Error::invalid("this request has no result to make again"))?;
                let again = sqlx::query("update drive_derivative set state = 'queued', note = null where tenant_id = $1 and id = $2 and state <> 'running'")
                    .bind(tenant)
                    .bind(d)
                    .execute(&mut **hc.tx)
                    .await?
                    .rows_affected();
                if again == 0 {
                    return Err(Error::Conflict("it is being made now: ask again when it is done".into()));
                }
                let waiting: Vec<Uuid> = sqlx::query_scalar("select id from e_drive_derivative_request where tenant_id = $1 and derivative = $2 for update")
                    .bind(tenant)
                    .bind(d.to_string())
                    .fetch_all(&mut **hc.tx)
                    .await?;
                for r in waiting {
                    let back: Doc = [("state".to_string(), json!("Queued")), ("note".to_string(), Value::Null)].into_iter().collect();
                    hc.kernel.set_values_tx(hc.ctx, hc.tx, "DriveDerivativeRequest", r, back).await?;
                }
                queue(hc.tx, tenant, d).await?;
                Ok(Some(json!({"id": request, "state": "Queued"})))
            }
            _ => Ok(None),
        }
    }
}

/// Answers a waiting request with its derivative's end, in `tx`, once: the state changes only from waiting, and the event
/// is written only with that change (it is at least once anyway: its readers compare the file with what they hold).
/// Returns whether this call answered it.
pub(crate) async fn finish(k: &Kernel, ctx: &Ctx, tx: &mut Tx, request: Uuid, d: &Derivative, result: Option<Uuid>) -> Result<bool> {
    let tenant = ctx.tenant;
    let state = request_state(&d.state);
    // The row is locked while it is read: of two runs answering it, the second finds it answered.
    type Row = (String, String, Option<String>, Option<String>, Option<String>);
    let row: Option<Row> =
        sqlx::query_as("select state, kind, source, for_entity, for_record from e_drive_derivative_request where tenant_id = $1 and id = $2 for update")
            .bind(tenant)
            .bind(request)
            .fetch_optional(&mut **tx)
            .await?;
    let Some((was, kind, source, for_entity, for_record)) = row else { return Ok(false) };
    if !matches!(was.as_str(), "Queued" | "Running") {
        return Ok(false);
    }
    let values: Doc = [("state", json!(state)), ("result_file", json!(result.map(|r| r.to_string()))), ("note", json!(d.note))]
        .into_iter()
        .map(|(n, v)| (n.to_string(), v))
        .collect();
    k.set_values_tx(ctx, tx, "DriveDerivativeRequest", request, values).await?;
    let payload = json!({
        "request": request, "kind": kind, "state": state, "source": source.and_then(|s| s.parse::<Uuid>().ok()),
        "for_entity": for_entity, "for_record": for_record.and_then(|r| r.parse::<Uuid>().ok()), "result_file": result,
    });
    outbox::enqueue_change(
        tx,
        tenant,
        "drive.derivative_ready",
        Origin { entity: "DriveDerivativeRequest", record_id: request, actor: None, legal_entity: None, version: None },
        payload,
    )
    .await?;
    Ok(true)
}

/// Tells one waiting request: when the result is for another record than the source's, a copy tied to it is made first,
/// outside any transaction. A request answered meanwhile by a racing run is left, and a copy made for nothing is removed.
pub(crate) async fn deliver(k: &Kernel, tenant: Uuid, request: Uuid) -> Result<()> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    type Row = (Option<String>, Option<String>, Option<String>, Option<String>);
    let r: Option<Row> = sqlx::query_as(
        "select derivative, source, for_entity, for_record from e_drive_derivative_request where tenant_id = $1 and id = $2 and state in ('Queued', 'Running')",
    )
    .bind(tenant)
    .bind(request)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((Some(derivative), Some(source_id), for_entity, for_record)) = r else { return Ok(()) };
    let (Ok(derivative), Ok(source_id)) = (derivative.parse::<Uuid>(), source_id.parse::<Uuid>()) else { return Ok(()) };
    let row: Option<(String, Option<Uuid>, Option<String>)> =
        sqlx::query_as("select state, result_file, note from drive_derivative where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(derivative)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((state, result_file, note)) = row else { return Ok(()) };
    let mut d = Derivative { id: derivative, state, result_file, note };
    let mut ctx = Ctx::system(tenant, k.registry.schema(tenant).await?);
    ctx.request_id = format!("drive-deliver-{}", Uuid::now_v7());
    if !d.is_final() {
        return Ok(());
    }
    let src = source(&mut tx, tenant, source_id).await?;
    let size: Option<i64> = match d.result_file {
        Some(f) => {
            sqlx::query_scalar("select size_bytes from file_object where tenant_id = $1 and id = $2").bind(tenant).bind(f).fetch_optional(&mut *tx).await?
        }
        None => None,
    };
    tx.commit().await?;
    let own = src.as_ref().map(|s| (s.entity.clone(), s.record.map(|r| r.to_string())));
    let wanted = (for_entity.clone(), for_record.clone());
    let mut copy = None;
    if let (Some(f), Some(own)) = (d.result_file, own)
        && d.state == "done"
        && own != wanted
        && let (Some(entity), Some(record)) = (for_entity.as_deref(), for_record.as_deref().and_then(|r| r.parse::<Uuid>().ok()))
    {
        if size.unwrap_or(0) > MOST_COPIED {
            d.state = "failed".into();
            d.note = Some("too large to copy: ask with the file's own record".into());
        } else {
            let made = k.copy_file(&ctx, f, Some((entity, record))).await?;
            copy = made["id"].as_str().and_then(|s| s.parse::<Uuid>().ok());
        }
    }
    let mut tx = k.db.tenant_tx(tenant).await?;
    let result = if d.state == "done" { copy.or(d.result_file) } else { None };
    let answered = finish(k, &ctx, &mut tx, request, &d, result).await?;
    tx.commit().await?;
    if !answered && let Some(c) = copy {
        let _ = k.remove_file(&ctx, c).await;
    }
    Ok(())
}
