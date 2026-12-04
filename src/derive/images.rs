//! Pictures (design S7, 2.5 and 2.6): the presets a workspace names, a picture's focal point, the thumbnail and preview
//! a card shows, and an image made for a URL (`/files/{file}/image/{spec}`), each only for someone who may view the file.

use super::{Kind, ensure, spec};
use crate::acl::{Grants, Level};
use crate::files;
use crate::ops::{Out, Params};
use crate::tree::{self, Kind as ItemKind};
use async_trait::async_trait;
use ferrum_domain::util::elevated;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, SiteResponse, Tx};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

/// An image variant made for a URL, at most this many for one version of a file.
const MOST_ON_REQUEST: i64 = 20;
/// A source up to this size is made in the request itself; a larger one is queued.
const NOW_BYTES: i64 = 10 << 20;
/// What a derived picture may be cached for: its version is in its address.
const CACHE: &str = "private, max-age=31536000, immutable";

/// The nearest size of the list.
fn snap(n: i64) -> i64 {
    spec::SIZES.iter().map(|s| *s as i64).min_by_key(|s| (s - n).abs()).unwrap_or(n)
}

/// A preset keeps to the sizes of the list and a crop that lies inside the picture.
pub struct PresetHook;

#[async_trait]
impl DocHook for PresetHook {
    async fn before_validate(&self, _hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        for side in ["width", "height"] {
            if let Some(n) = doc.get(side).and_then(Value::as_i64) {
                doc.insert(side.into(), json!(snap(n)));
            }
        }
        let name = doc.get("preset_name").and_then(Value::as_str).unwrap_or_default();
        if !(1..=40).contains(&name.len()) || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err(Error::field("preset_name", "is lower-case letters, digits and -, 40 at most"));
        }
        let has = |k: &str| doc.get(k).is_some_and(|v| !v.is_null());
        if !has("width") && !has("height") {
            return Err(Error::field("width", "give a width, a height or both"));
        }
        // The same rule as an image's own spec: what would be refused there is refused here.
        spec::image(&preset_spec(doc)).map(|_| ()).map_err(|e| Error::field("width", e))
    }
}

/// The spec a preset's fields stand for.
fn preset_spec(doc: &Doc) -> Value {
    let mut o = serde_json::Map::new();
    for k in ["width", "height", "fit", "format", "quality", "crop"] {
        if let Some(v) = doc.get(k).filter(|v| !v.is_null()) {
            o.insert(k.into(), v.clone());
        }
    }
    Value::Object(o)
}

/// An image spec as asked (a preset's name, or sizes and the rest), in its canonical form with a preset resolved. A crop
/// comes from a preset, or from an app (`app`): not from a person's own ask.
pub(crate) async fn resolve(tx: &mut Tx, tenant: Uuid, asked: &Value, app: bool) -> std::result::Result<Value, String> {
    if let Some(name) = asked.get("preset").and_then(Value::as_str) {
        let row: Option<(Option<i64>, Option<i64>, String, String, Option<i64>, Option<Value>)> =
            sqlx::query_as("select width, height, fit, format, quality, crop from e_drive_image_preset where tenant_id = $1 and preset_name = $2")
                .bind(tenant)
                .bind(name)
                .fetch_optional(&mut **tx)
                .await
                .map_err(|e| e.to_string())?;
        let (width, height, fit, format, quality, crop) = row.ok_or_else(|| format!("there is no preset named {name}"))?;
        return spec::image(&json!({"width": width, "height": height, "fit": fit, "format": format, "quality": quality, "crop": crop}));
    }
    if !app && asked.get("crop").is_some_and(|c| !c.is_null()) {
        return Err("a crop comes from a preset".into());
    }
    spec::image(asked)
}

/// The focal point of the picture a stored file is the bytes of (the Drive file's), in a transaction.
pub(crate) async fn focal_tx(tx: &mut Tx, tenant: Uuid, source: Uuid) -> Result<Option<(f64, f64)>> {
    let row: Option<(Option<f64>, Option<f64>)> = sqlx::query_as(
        "select f.focal_x::float8, f.focal_y::float8 from file_object o join e_drive_file f on f.tenant_id = o.tenant_id and f.id = o.record_id \
         where o.tenant_id = $1 and o.id = $2 and o.entity = 'DriveFile'",
    )
    .bind(tenant)
    .bind(source)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.and_then(|(x, y)| Some((x?, y?))))
}

pub(crate) async fn focal(k: &Kernel, tenant: Uuid, source: Uuid) -> Result<Option<(f64, f64)>> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let f = focal_tx(&mut tx, tenant, source).await?;
    tx.commit().await?;
    Ok(f)
}

/// `set_focal_point`: where a picture's covers are centred, `x` and `y` from 0 to 1; both empty clears it. Edit access, images only.
pub async fn set_focal_point(k: &Kernel, ctx: &Ctx, tx: &mut Tx, g: &Grants, p: &Params<'_>) -> Out {
    let file = tree::open_kind(tx, ctx, g, ItemKind::File, p.req_uuid("file")?, Level::Edit, true).await?;
    if file.file_type.as_deref() != Some("Image") {
        return Err(Error::invalid("a focal point is for pictures"));
    }
    let part = |key: &str| -> Result<Option<f64>> {
        match p.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            // A decimal parameter may come as a number or as its text.
            Some(v) => v
                .as_f64()
                .or_else(|| v.as_str().and_then(|t| t.trim().parse::<f64>().ok()))
                .filter(|n| (0.0..=1.0).contains(n))
                .map(|n| Some((n * 10_000.0).round() / 10_000.0))
                .ok_or_else(|| Error::field(key, "is from 0 to 1")),
        }
    };
    let (x, y) = (part("x")?, part("y")?);
    if x.is_some() != y.is_some() {
        return Err(Error::field("y", "give both x and y, or neither to clear it"));
    }
    let values: Doc = [("focal_x", json!(x)), ("focal_y", json!(y))].into_iter().map(|(n, v)| (n.to_string(), v)).collect();
    k.update_tx(&elevated(ctx), tx, "DriveFile", file.id, values, None).await?;
    tree::log(tx, ctx, &file, "Focal Point", json!({"x": x, "y": y})).await?;
    Ok(json!({"file": file.id, "focal_x": x, "focal_y": y}))
}

fn pending(state: &str) -> SiteResponse {
    SiteResponse {
        status: 404,
        content_type: "application/json".into(),
        headers: vec![("retry-after".into(), "5".into())],
        body: json!({"state": state}).to_string().into_bytes(),
    }
}

/// The derived file as a card or a preview shows it.
async fn stream(k: &Kernel, tenant: Uuid, result: Uuid) -> Result<SiteResponse> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let ct: Option<String> =
        sqlx::query_scalar("select content_type from file_object where tenant_id = $1 and id = $2").bind(tenant).bind(result).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    let headers = vec![
        ("cache-control".to_string(), CACHE.to_string()),
        ("x-content-type-options".into(), "nosniff".into()),
        ("content-security-policy".into(), "default-src 'none'; sandbox".into()),
    ];
    Ok(SiteResponse::file(200, ct.as_deref().unwrap_or("application/octet-stream"), headers, result))
}

/// `GET /files/{file}/thumbnail` and `/preview` (`?v=` a version): the derivative of that version, for whoever may view the
/// file; nothing is logged (as a card's thumbnail is not a view). Not made yet: 404 with `retry-after`, the card shows its
/// icon; an Office file's preview is its PDF, asked for when first opened.
pub async fn serve(k: &Kernel, ctx: &Ctx, file: Uuid, preview: bool, version: Option<i64>) -> Result<SiteResponse> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let g = Grants::load(&mut tx, ctx).await?;
    let d = files::prepare_download(&mut tx, ctx, &g, file, version).await?;
    let office = super::is_office(&d.content_type);
    let kind = match (preview, office) {
        (false, _) => Kind::Thumbnail,
        (true, true) => Kind::Pdf,
        (true, false) => Kind::Preview,
    };
    if kind == Kind::Pdf && !k.pdf_enabled() {
        tx.commit().await?;
        return Err(Error::Unavailable("no document converter: FERRUM_PDF_URL is not set".into()));
    }
    let derivative = ensure(&mut tx, ctx.tenant, d.object, kind, &json!({}), None, false).await?;
    tx.commit().await?;
    match (derivative.state.as_str(), derivative.result_file) {
        ("done", Some(result)) => stream(k, ctx.tenant, result).await,
        ("queued" | "running", _) => Ok(pending(&derivative.state)),
        _ => Err(Error::NotFound("preview".into())),
    }
}

/// The canonical spec an image URL names: sizes `w{W}-h{H}-{fit}-{format}[-q{Q}]` or a preset's name.
fn from_url(s: &str) -> Value {
    let (mut o, mut named) = (serde_json::Map::new(), false);
    for t in s.split('-') {
        match (t.as_bytes().first(), t.get(1..).and_then(|n| n.parse::<u64>().ok())) {
            (Some(b'w'), Some(n)) => o.insert("width".into(), json!(n)),
            (Some(b'h'), Some(n)) => o.insert("height".into(), json!(n)),
            (Some(b'q'), Some(n)) => o.insert("quality".into(), json!(n)),
            _ if ["contain", "cover", "exact"].contains(&t) => o.insert("fit".into(), json!(t)),
            _ if ["jpeg", "png", "webp"].contains(&t) => o.insert("format".into(), json!(t)),
            _ => {
                named = true;
                None
            }
        };
    }
    if named { json!({"preset": s}) } else { Value::Object(o) }
}

/// `GET /files/{file}/image/{spec}`: a picture in a size and format asked for, made once and kept (evicted when unused
/// for 30 days). A person at most 120 a minute and 20 variants a version. A small source is made in the request; a
/// larger one is queued and answered 202 until it is done.
pub async fn serve_image(k: &Kernel, ctx: &Ctx, file: Uuid, asked: &str, version: Option<i64>) -> Result<SiteResponse> {
    k.rate_limit(&format!("drive|img|{}|{}", ctx.tenant, ctx.user), Duration::from_secs(60), 120, "too many pictures asked for: use a preset").await?;
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let g = Grants::load(&mut tx, ctx).await?;
    let d = files::prepare_download(&mut tx, ctx, &g, file, version).await?;
    if !d.content_type.starts_with("image/") {
        return Err(Error::NotFound("image".into()));
    }
    let named = from_url(asked);
    // A preset's picture is the workspace's own size, kept like a thumbnail: not an on-request variant (no eviction, not
    // counted in the twenty a version may have made for addresses).
    let preset = named.get("preset").is_some();
    let canonical = resolve(&mut tx, ctx.tenant, &named, false).await.map_err(|e| Error::field("spec", e))?;
    let focal = focal_tx(&mut tx, ctx.tenant, d.object).await?;
    let known: bool =
        sqlx::query_scalar("select exists (select 1 from drive_derivative where tenant_id = $1 and source = $2 and kind = 'image' and spec_digest = $3)")
            .bind(ctx.tenant)
            .bind(d.object)
            .bind(spec::digest("image", &canonical, focal))
            .fetch_one(&mut *tx)
            .await?;
    if !known {
        if !preset {
            let held: i64 = sqlx::query_scalar("select count(*) from drive_derivative where tenant_id = $1 and source = $2 and on_request")
                .bind(ctx.tenant)
                .bind(d.object)
                .fetch_one(&mut *tx)
                .await?;
            if held >= MOST_ON_REQUEST {
                return Err(Error::TooManyRequests("this picture has as many sizes made for addresses as it may: use a preset".into()));
            }
        }
        super::too_many(&mut tx, ctx.tenant).await?;
    }
    let derivative = ensure(&mut tx, ctx.tenant, d.object, Kind::Image, &canonical, focal, !preset).await?;
    tx.commit().await?;
    let mut derivative = derivative;
    if derivative.state == "queued" && d.file.size <= NOW_BYTES {
        // Made now, as the job would: a small picture takes a moment.
        let _ = super::run(k, ctx.tenant, derivative.id).await;
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        let row: Option<(String, Option<Uuid>)> = sqlx::query_as("select state, result_file from drive_derivative where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(derivative.id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        if let Some((state, result)) = row {
            derivative.state = state;
            derivative.result_file = result;
        }
    }
    match (derivative.state.as_str(), derivative.result_file) {
        ("done", Some(result)) => stream(k, ctx.tenant, result).await,
        ("queued" | "running", _) => Ok(SiteResponse::json(202, &json!({"state": derivative.state}))),
        _ => Err(Error::NotFound("image".into())),
    }
}
