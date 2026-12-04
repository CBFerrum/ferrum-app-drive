//! What Drive makes of stored files (design S7, slices D1 and D2): a PDF's or an Office file's words, a picture's
//! thumbnail and preview, a PDF of an Office file, a picture in a size asked for, a video's poster, web copy and
//! subtitles, the words of a scanned PDF. Each result is made once per stored file (a new version is a new stored file),
//! kind and spec, by a job, outside any transaction; every parser runs in the platform's confined helper process
//! ([`helper`] is its entry, registered as `drive.parse`).
//!
//! * [`parse`]: the makers, functions of a file's bytes alone (D1). [`spec`]: what an image result is asked as.
//! * [`ensure`] queues a result (a row of `drive_derivative`, one job); the job [`DeriveJob`] makes it; [`deliver_all`]
//!   tells the requests (`DriveDerivativeRequest`, [`request`]) waiting for it, once each.
//! * Drive's own files ask for their thumbnail and words when a version is stored ([`for_version`]); upkeep ([`upkeep`])
//!   re-queues what was skipped, stuck or made by an older tool, backfills older files and evicts unused variants.

pub(crate) mod images;
pub(crate) mod media;
pub(crate) mod ocr;
pub(crate) mod parse;
pub(crate) mod request;
pub(crate) mod spec;

use crate::content;
use async_trait::async_trait;
use ferrum_kernel::helper::Limits;
use ferrum_kernel::jobs::{Job, JobHandler, NewJob};
use ferrum_kernel::{Ctx, Error, Kernel, Result, Tx};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

/// The most requests (queued or running derivatives) a workspace may have waiting.
const WAITING: i64 = 10_000;
/// The most characters a result's words are kept.
const MAX_WORDS: usize = parse::MAX_CHARS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Thumbnail,
    Preview,
    Pdf,
    Image,
    Poster,
    WebVideo,
    Subtitles,
    Ocr,
}

impl Kind {
    pub(crate) const ALL: [Kind; 9] =
        [Kind::Text, Kind::Thumbnail, Kind::Preview, Kind::Pdf, Kind::Image, Kind::Poster, Kind::WebVideo, Kind::Subtitles, Kind::Ocr];

    pub(crate) fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name() == s)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Text => "text",
            Kind::Thumbnail => "thumbnail",
            Kind::Preview => "preview",
            Kind::Pdf => "pdf",
            Kind::Image => "image",
            Kind::Poster => "poster",
            Kind::WebVideo => "web_video",
            Kind::Subtitles => "subtitles",
            Kind::Ocr => "ocr",
        }
    }

    /// The maker's version: raising one makes upkeep make that kind's results again (U3).
    pub(crate) fn tool(self) -> i32 {
        1
    }

    /// Words, kept in a table rather than as a file.
    fn words(self) -> bool {
        matches!(self, Kind::Text | Kind::Ocr)
    }
}

/// A derivative row as a caller needs it.
#[derive(Debug, Clone)]
pub(crate) struct Derivative {
    pub id: Uuid,
    pub state: String,
    pub result_file: Option<Uuid>,
    pub note: Option<String>,
}

impl Derivative {
    pub(crate) fn is_final(&self) -> bool {
        matches!(self.state.as_str(), "done" | "failed" | "skipped")
    }
}

/// Registered as the helper `drive.parse`: what [`parse::run`] makes, as a header line (`{content_type, facts}`) and the bytes.
pub(crate) fn helper(input: &[u8], args: &Value) -> std::result::Result<Vec<u8>, String> {
    let made = parse::run(input, args)?;
    let mut out = serde_json::to_vec(&json!({"content_type": made.content_type, "facts": made.facts})).map_err(|e| e.to_string())?;
    out.push(b'\n');
    out.extend(made.bytes);
    Ok(out)
}

/// What the helper made.
pub(crate) struct Output {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub facts: Value,
}

fn unpack(out: Vec<u8>) -> Result<Output> {
    let split = out.iter().position(|b| *b == b'\n').ok_or_else(|| Error::internal("a helper's answer has no header"))?;
    let head: Value = serde_json::from_slice(&out[..split]).map_err(Error::internal)?;
    Ok(Output {
        content_type: head["content_type"].as_str().unwrap_or("application/octet-stream").to_string(),
        facts: head["facts"].clone(),
        bytes: out[split + 1..].to_vec(),
    })
}

/// Why a result was not made, as the job ends it: this file cannot be made into it (`Failed`), this server cannot make
/// it yet (`Skipped`), or something may pass and it is tried again (`Retry`).
#[derive(Debug)]
pub(crate) enum Stop {
    Failed(String),
    Skipped(String),
    Retry(Error),
}

impl From<sqlx::Error> for Stop {
    fn from(e: sqlx::Error) -> Stop {
        Stop::Retry(e.into())
    }
}

impl From<Error> for Stop {
    fn from(e: Error) -> Stop {
        match e {
            Error::Invalid(why) => Stop::Failed(why),
            other => Stop::Retry(other),
        }
    }
}

/// One run of the helper `drive.parse`. The platform runs helpers only where the operator has configured a sandbox for
/// them: without one it says the helper is unavailable, which is `Skipped` here (made once the operator sets it up).
pub(crate) async fn parse_in_helper(k: &Kernel, args: Value, input: &[u8], limits: Limits) -> std::result::Result<Output, Stop> {
    match k.run_helper("drive.parse", &args, input, limits).await {
        Ok(out) => Ok(unpack(out)?),
        Err(Error::Unavailable(why)) => Err(Stop::Skipped(why)),
        Err(e) => Err(e.into()),
    }
}

/// The helper's limits by what it does (design 2.4): memory in MB, processor and wall seconds, output bytes.
pub(crate) fn limits(op: &str) -> Limits {
    match op {
        "pdf_text" => Limits { memory_mb: 1024, cpu_secs: 30, wall_secs: 60, max_output: 4 << 20 },
        "office_text" => Limits { memory_mb: 512, cpu_secs: 20, wall_secs: 40, max_output: 4 << 20 },
        _ => Limits { memory_mb: 1024, cpu_secs: 20, wall_secs: 40, max_output: 48 << 20 },
    }
}

/// Queues the job that makes derivative `id` (one at a time by its dedupe key).
pub(crate) async fn queue(tx: &mut Tx, tenant: Uuid, id: Uuid) -> Result<()> {
    let mut job = NewJob::new("drive.derive", json!({"derivative": id}));
    job.priority = ferrum_kernel::outbox::PRIORITY_BULK;
    job.dedupe_key = Some(id.to_string());
    ferrum_kernel::jobs::enqueue(tx, tenant, None, job).await?;
    Ok(())
}

/// The row for (`source`, `kind`, `spec`), made if it is new, and queued if it is waiting: one result for equal asks
/// (`unique (tenant_id, source, kind, spec_digest)`), one job (by its dedupe key). An on-request variant that was used
/// is noted at most daily, for eviction. `focal` is the picture's focal point, which only a cover depends on.
pub(crate) async fn ensure(
    tx: &mut Tx,
    tenant: Uuid,
    source: Uuid,
    kind: Kind,
    canonical: &Value,
    focal: Option<(f64, f64)>,
    on_request: bool,
) -> Result<Derivative> {
    let digest = spec::digest(kind.name(), canonical, focal);
    sqlx::query(
        "insert into drive_derivative (tenant_id, id, source, kind, spec, spec_digest, tool, on_request) values ($1, $2, $3, $4, $5, $6, $7, $8) \
         on conflict (tenant_id, source, kind, spec_digest) do nothing",
    )
    .bind(tenant)
    .bind(Uuid::now_v7())
    .bind(source)
    .bind(kind.name())
    .bind(canonical)
    .bind(&digest)
    .bind(kind.tool())
    .bind(on_request)
    .execute(&mut **tx)
    .await?;
    let (id, state, result_file, note, used): (Uuid, String, Option<Uuid>, Option<String>, bool) = sqlx::query_as(
        "select id, state, result_file, note, on_request from drive_derivative where tenant_id = $1 and source = $2 and kind = $3 and spec_digest = $4 for share",
    )
    .bind(tenant)
    .bind(source)
    .bind(kind.name())
    .bind(&digest)
    .fetch_one(&mut **tx)
    .await?;
    if state == "queued" {
        queue(tx, tenant, id).await?;
    } else if state == "done" && used {
        sqlx::query("update drive_derivative set last_used_at = now() where tenant_id = $1 and id = $2 and (last_used_at is null or last_used_at < now() - interval '1 day')")
            .bind(tenant)
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(Derivative { id, state, result_file, note })
}

/// A new stored version of a Drive file: its thumbnail and, for what has words, its text, are asked for in the same
/// transaction (no request rows: Drive reads its own table). Live documents keep their words themselves.
pub(crate) async fn for_version(tx: &mut Tx, tenant: Uuid, object: Uuid, file_type: &str, content_type: &str) -> Result<()> {
    if content_type == content::FDOC {
        return Ok(());
    }
    if matches!(file_type, "Image" | "PDF" | "Document" | "Spreadsheet" | "Presentation" | "Video") {
        ensure(tx, tenant, object, Kind::Thumbnail, &json!({}), None, false).await?;
    }
    if matches!(file_type, "PDF" | "Document" | "Spreadsheet" | "Presentation" | "Text") {
        ensure(tx, tenant, object, Kind::Text, &json!({}), None, false).await?;
    }
    Ok(())
}

/// What a source is, as the job and the request need it.
pub(crate) struct Source {
    pub name: String,
    pub content_type: String,
    pub size: i64,
    pub entity: Option<String>,
    pub record: Option<Uuid>,
    pub scan_status: String,
}

/// The stored file `id` of this workspace (a kind of file an app keeps for its own work, an entity with a dot, is none).
pub(crate) async fn source(tx: &mut Tx, tenant: Uuid, id: Uuid) -> Result<Option<Source>> {
    let row: Option<(String, String, i64, Option<String>, Option<Uuid>, String)> =
        sqlx::query_as("select file_name, content_type, size_bytes, entity, record_id, scan_status from file_object where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(row
        .map(|(name, content_type, size, entity, record, scan_status)| Source { name, content_type, size, entity, record, scan_status })
        .filter(|s| !s.entity.as_deref().is_some_and(|e| e.contains('.'))))
}

/// The job `drive.derive`: makes one derivative and tells the requests waiting for it.
pub struct DeriveJob;

#[async_trait]
impl JobHandler for DeriveJob {
    fn kind(&self) -> &'static str {
        "drive.derive"
    }
    fn title(&self) -> &'static str {
        "File processing"
    }
    fn timeout(&self) -> Duration {
        Duration::from_secs(4000)
    }
    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let derivative: Uuid =
            job.payload["derivative"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| Error::invalid("a derivative job without its derivative"))?;
        run(k, job.tenant_id, derivative).await?;
        Ok(json!({"derivative": derivative}))
    }
}

async fn system(k: &Kernel, tenant: Uuid) -> Result<Ctx> {
    let mut ctx = Ctx::system(tenant, k.registry.schema(tenant).await?);
    ctx.request_id = format!("drive-derive-{}", Uuid::now_v7());
    Ok(ctx)
}

struct Row {
    source: Uuid,
    kind: Kind,
    spec: Value,
}

async fn run(k: &Kernel, tenant: Uuid, id: Uuid) -> Result<()> {
    // Tx A: take it. Nothing is made unless this run moved it from queued to running.
    let mut tx = k.db.tenant_tx(tenant).await?;
    let taken: Option<(Uuid, String, Value)> = sqlx::query_as(
        "update drive_derivative set state = 'running', attempts = attempts + 1 where tenant_id = $1 and id = $2 and state = 'queued' returning source, kind, spec",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((source, kind, spec)) = taken else {
        // Gone: nothing to do. Final already (an earlier attempt finished but did not deliver): deliver now.
        let state: Option<String> =
            sqlx::query_scalar("select state from drive_derivative where tenant_id = $1 and id = $2").bind(tenant).bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        if matches!(state.as_deref(), Some("done" | "failed" | "skipped")) {
            deliver_all(k, tenant, id).await?;
        }
        return Ok(());
    };
    tx.commit().await?;
    let Some(kind) = Kind::parse(&kind) else { return settle(k, tenant, id, Err(Stop::Failed("this kind is not made".into())), None).await };
    let row = Row { source, kind, spec };
    let made = make(k, tenant, &row).await;
    settle(k, tenant, id, made, Some(&row)).await
}

/// Makes `row`'s result: read the source, run its maker outside any transaction, keep what it made.
async fn make(k: &Kernel, tenant: Uuid, row: &Row) -> std::result::Result<Made, Stop> {
    if let Some(missing) = missing_component(k, row.kind) {
        return Err(Stop::Skipped(missing.into()));
    }
    let ctx = system(k, tenant).await?;
    let mut tx = k.db.tenant_tx(tenant).await?;
    let src = source(&mut tx, tenant, row.source).await?;
    tx.commit().await?;
    let Some(src) = src else { return Err(Stop::Failed("the file is gone".into())) };
    if src.scan_status == "infected" {
        return Err(Stop::Failed("the file is held back by the malware scanner".into()));
    }
    let output = match row.kind {
        Kind::Text | Kind::Thumbnail | Kind::Preview | Kind::Pdf | Kind::Image => local(k, &ctx, row, &src).await?,
        Kind::Poster | Kind::Subtitles => media::make(k, &ctx, row.source, row.kind, &row.spec, &src).await?,
        // A web copy of a video can be a gigabyte: it is kept from the file it was made in, never held whole.
        Kind::WebVideo => return media::web_video(k, &ctx, row.source, &src).await.map(|(file, facts)| Made { file: Some(file), words: None, facts }),
        Kind::Ocr => ocr::make(k, &ctx, row.source, &src).await?,
    };
    // The result's words stay in a table; its bytes become a stored file tied to the source's own record.
    if row.kind.words() || output.bytes.is_empty() {
        let words = String::from_utf8_lossy(&output.bytes).chars().take(MAX_WORDS).collect::<String>();
        return Ok(Made { file: None, words: Some(words), facts: output.facts });
    }
    let name = format!("{}.{}.{}", content::stem(&src.name, false), row.kind.name(), extension(&output.content_type));
    let attach = src.entity.as_deref().zip(src.record);
    let stored = k.store_file(&ctx, attach, &name, &output.content_type, &output.bytes).await?;
    let file: Uuid = stored["id"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| Error::internal("the file store returned no id"))?;
    Ok(Made { file: Some(file), words: None, facts: output.facts })
}

/// The most bytes of a source each kind is made from, in MB.
fn most_mb(kind: Kind, ct: &str) -> i64 {
    match (kind, ct) {
        (Kind::Text, c) if c.starts_with("text/") || c == "application/json" => 10,
        (Kind::Image | Kind::Thumbnail | Kind::Preview, c) if c.starts_with("image/") => 50,
        (Kind::Pdf, _) => 50,
        _ => 100,
    }
}

fn is_office(ct: &str) -> bool {
    matches!(content::file_type(ct), "Document" | "Spreadsheet" | "Presentation")
        && ct != content::FDOC
        && !matches!(
            ct,
            "application/msword"
                | "application/vnd.ms-excel"
                | "application/vnd.ms-powerpoint"
                | "application/epub+zip"
                | "text/csv"
                | "text/tab-separated-values"
        )
}

fn helper_args(op: &str, extra: Value) -> Value {
    let mut args = json!({"op": op});
    if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
        a.extend(e.clone());
    }
    args
}

/// The kinds made from the bytes alone (design 2.4, "Kinds, makers and confinement"): each parser in the helper.
async fn local(k: &Kernel, ctx: &Ctx, row: &Row, src: &Source) -> std::result::Result<Output, Stop> {
    let ct = src.content_type.as_str();
    let (image, pdf, office, video) = (ct.starts_with("image/"), ct == "application/pdf", is_office(ct), ct.starts_with("video/"));
    let note = |what: &str| Stop::Failed(format!("{what} is not made from {} files", content::file_type(ct)));
    if src.size > most_mb(row.kind, ct) << 20 {
        return Err(Stop::Failed(format!("the file is larger than {} MB", most_mb(row.kind, ct))));
    }
    if ct == content::FDOC {
        return Err(Stop::Failed("a document edited live keeps its words itself".into()));
    }
    let side = if row.kind == Kind::Preview { 1600 } else { 320 };
    // A video's picture is its poster, drawn at the side asked.
    if video && matches!(row.kind, Kind::Thumbnail | Kind::Preview) {
        let poster = media::make(k, ctx, row.source, Kind::Poster, &json!({}), src).await?;
        return parse_in_helper(k, helper_args("picture", json!({"side": side})), &poster.bytes, limits("picture")).await;
    }
    let (_, _, data) = k.read_file(ctx, row.source).await?;
    match row.kind {
        Kind::Text if ct.starts_with("text/") || ct == "application/json" => {
            let words: String = String::from_utf8_lossy(&data).chars().take(MAX_WORDS).collect();
            Ok(Output { bytes: words.into_bytes(), content_type: "text/plain".into(), facts: json!({}) })
        }
        Kind::Text if pdf => parse_in_helper(k, helper_args("pdf_text", json!({})), &data, limits("pdf_text")).await,
        Kind::Text if office => parse_in_helper(k, helper_args("office_text", json!({})), &data, limits("office_text")).await,
        Kind::Text => Err(note("words")),
        Kind::Thumbnail | Kind::Preview if image => parse_in_helper(k, helper_args("picture", json!({"side": side})), &data, limits("picture")).await,
        Kind::Thumbnail | Kind::Preview if pdf => parse_in_helper(k, helper_args("pdf_page", json!({"side": side})), &data, limits("pdf_page")).await,
        Kind::Thumbnail | Kind::Preview if office => {
            // The picture the file carries of its first page; without one, its PDF's first page.
            match parse_in_helper(k, helper_args("office_picture", json!({})), &data, limits("office_picture")).await {
                Ok(out) => Ok(out),
                Err(Stop::Failed(_)) if k.pdf_enabled() => {
                    let converted = k.convert_to_pdf(&src.name, &data).await?;
                    parse_in_helper(k, helper_args("pdf_page", json!({"side": side})), &converted, limits("pdf_page")).await
                }
                Err(Stop::Failed(_)) => Err(Stop::Skipped("a picture of this file needs the document converter (FERRUM_PDF_URL)".into())),
                Err(other) => Err(other),
            }
        }
        Kind::Thumbnail | Kind::Preview => Err(note("a picture")),
        Kind::Pdf if office || ct == "application/rtf" || ct.starts_with("text/") => {
            let converted = k.convert_to_pdf(&src.name, &data).await?;
            let facts = match parse_in_helper(k, helper_args("pdf_text", json!({})), &converted, limits("pdf_text")).await {
                Ok(o) => json!({"pages": o.facts["pages"]}),
                Err(_) => json!({}),
            };
            Ok(Output { bytes: converted, content_type: "application/pdf".into(), facts })
        }
        Kind::Pdf => Err(note("a PDF")),
        Kind::Image if image => {
            let focal = images::focal(k, ctx.tenant, row.source).await?;
            let args = helper_args("variant", json!({"spec": row.spec, "focal": focal.map(|(x, y)| json!({"x": x, "y": y}))}));
            parse_in_helper(k, args, &data, limits("variant")).await
        }
        Kind::Image => Err(note("an image")),
        _ => Err(Stop::Failed("this kind is made elsewhere".into())),
    }
}

pub(crate) fn extension(content_type: &str) -> &'static str {
    match content_type.split(';').next().unwrap_or("").trim() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "application/pdf" => "pdf",
        "video/mp4" => "mp4",
        "text/vtt" => "vtt",
        "text/plain" => "txt",
        _ => "bin",
    }
}

/// What a component of the kind needs and this server has not got, in words (the kind is then skipped, and made when
/// it is set up: upkeep U1).
fn missing_component(k: &Kernel, kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Pdf if !k.pdf_enabled() => Some("the document converter is not set up (FERRUM_PDF_URL)"),
        // Nothing reads a video outside the operator's sandbox: that is said first, as for every file helper.
        Kind::Poster | Kind::WebVideo | Kind::Subtitles if k.settings.helper_sandbox.as_ref().is_none_or(|w| w.is_empty()) => {
            Some(ferrum_kernel::helper::NOT_CONFIGURED)
        }
        Kind::Poster | Kind::WebVideo | Kind::Subtitles if media::ffmpeg().is_none() => Some("video processing is not set up"),
        Kind::Ocr if ocr::url().is_none() => Some("text recognition is not set up"),
        _ => None,
    }
}

/// What a maker kept.
pub(crate) struct Made {
    file: Option<Uuid>,
    words: Option<String>,
    facts: Value,
}

/// Tx B: records how the run ended, only if this run still owns the derivative (`running`): a source deleted meanwhile
/// took the row with it, and what was kept for it is removed. Then the requests waiting are told, after the commit.
async fn settle(k: &Kernel, tenant: Uuid, id: Uuid, made: std::result::Result<Made, Stop>, row: Option<&Row>) -> Result<()> {
    let (state, note, kept) = match made {
        Ok(m) => ("done", None, Some(m)),
        Err(Stop::Failed(why)) => ("failed", Some(why), None),
        Err(Stop::Skipped(why)) => ("skipped", Some(why), None),
        // Tried again: back to queued with the attempt counted, and the job's retry takes it (the job ends in error).
        Err(Stop::Retry(e)) => {
            let mut tx = k.db.tenant_tx(tenant).await?;
            sqlx::query("update drive_derivative set state = 'queued' where tenant_id = $1 and id = $2 and state = 'running'")
                .bind(tenant)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Err(e);
        }
    };
    let ctx = system(k, tenant).await?;
    let mut tx = k.db.tenant_tx(tenant).await?;
    let note = note.map(|n| n.chars().take(500).collect::<String>());
    let (file, facts) = kept.as_ref().map(|m| (m.file, m.facts.clone())).unwrap_or((None, json!({})));
    let done = sqlx::query(
        "update drive_derivative set state = $3, result_file = $4, facts = $5, note = $6, done_at = now() where tenant_id = $1 and id = $2 and state = 'running'",
    )
    .bind(tenant)
    .bind(id)
    .bind(state)
    .bind(file)
    .bind(&facts)
    .bind(&note)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if done == 0 {
        // Deleted or reset meanwhile: what was made for it is not wanted.
        tx.rollback().await?;
        if let Some(f) = file {
            let _ = k.remove_file(&ctx, f).await;
        }
        return Ok(());
    }
    if let (Some(m), Some(row)) = (&kept, row)
        && let Some(words) = &m.words
    {
        sqlx::query(
            "insert into drive_derived_text (tenant_id, derivative, words) values ($1, $2, $3) on conflict (tenant_id, derivative) do update set words = excluded.words",
        )
        .bind(tenant)
        .bind(id)
        .bind(words)
        .execute(&mut *tx)
        .await?;
        // The words of the file's current version are what Drive's search reads (a stored file that is not its current version writes nothing).
        let current: Option<Uuid> = sqlx::query_scalar(
            "select f.id from e_drive_file f join e_drive_file_version v on v.tenant_id = f.tenant_id and v.id = f.current_version \
             where f.tenant_id = $1 and v.stored_file = $2 and f.content_type <> $3 for update of f",
        )
        .bind(tenant)
        .bind(row.source.to_string())
        .bind(content::FDOC)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(file) = current {
            sqlx::query(
                "insert into drive_doc_words (tenant_id, file, words) values ($1, $2, $3) on conflict (tenant_id, file) do update set words = excluded.words",
            )
            .bind(tenant)
            .bind(file)
            .bind(words)
            .execute(&mut *tx)
            .await?;
        }
        // A scan has no words of its own: text recognition reads it, where the operator has set it up.
        if row.kind == Kind::Text && m.facts["scanned"] == json!(true) && ocr::url().is_some() {
            ensure(&mut tx, tenant, row.source, Kind::Ocr, &json!({}), None, false).await?;
        }
    }
    tx.commit().await?;
    deliver_all(k, tenant, id).await
}

/// Tells every request waiting for derivative `d`, each once.
pub(crate) async fn deliver_all(k: &Kernel, tenant: Uuid, d: Uuid) -> Result<()> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "select id from e_drive_derivative_request where tenant_id = $1 and derivative = $2 and state in ('Queued', 'Running') order by created_at",
    )
    .bind(tenant)
    .bind(d.to_string())
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    for r in waiting {
        request::deliver(k, tenant, r).await?;
    }
    Ok(())
}

/// Whether the workspace has too many results waiting to take another request.
pub(crate) async fn too_many(tx: &mut Tx, tenant: Uuid) -> Result<()> {
    let n: i64 = sqlx::query_scalar("select count(*) from drive_derivative where tenant_id = $1 and state in ('queued', 'running')")
        .bind(tenant)
        .fetch_one(&mut **tx)
        .await?;
    if n >= WAITING {
        return Err(Error::TooManyRequests(format!("Drive has {WAITING} files waiting to be processed; ask again later")));
    }
    Ok(())
}

/// Every-minute work (U1 to U5, U7), each bounded, each row in a transaction of its own or one short one.
pub(crate) async fn upkeep(k: &Kernel, tenant: Uuid) -> Result<()> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    // U1: skipped for want of a component, tried again hourly; failed for want of room, tried again after a day.
    let again: Vec<Uuid> = sqlx::query_scalar(
        "select id from drive_derivative where tenant_id = $1 and ((state = 'skipped' and done_at < now() - interval '1 hour') \
         or (state = 'failed' and note like '%storage%full%' and done_at < now() - interval '1 day')) order by done_at limit 50",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    // U2: queued or running with no live job (a replica died, or the job ran out of attempts), queued again.
    let stuck: Vec<Uuid> = sqlx::query_scalar(
        "select d.id from drive_derivative d where d.tenant_id = $1 and d.state in ('queued', 'running') and d.created_at < now() - interval '10 minutes' \
         and not exists (select 1 from job j where j.tenant_id = d.tenant_id and j.kind = 'drive.derive' and j.dedupe_key = d.id::text and j.status in ('queued', 'running')) limit 50",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    // U3: made by an older tool.
    let old: Vec<Uuid> = {
        let mut ids = Vec::new();
        for kind in Kind::ALL {
            let rows: Vec<Uuid> =
                sqlx::query_scalar("select id from drive_derivative where tenant_id = $1 and state = 'done' and kind = $2 and tool < $3 limit 50")
                    .bind(tenant)
                    .bind(kind.name())
                    .bind(kind.tool())
                    .fetch_all(&mut *tx)
                    .await?;
            ids.extend(rows);
        }
        ids.truncate(50);
        ids
    };
    for id in again.iter().chain(&stuck).chain(&old) {
        sqlx::query("update drive_derivative set state = 'queued', note = null where tenant_id = $1 and id = $2 and state <> 'queued'")
            .bind(tenant)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        queue(&mut tx, tenant, *id).await?;
    }
    // U4: current versions of Drive's files with no thumbnail or text row yet (files made before Drive made them).
    for (kind, types) in [
        (Kind::Thumbnail, &["Image", "PDF", "Document", "Spreadsheet", "Presentation", "Video"][..]),
        (Kind::Text, &["PDF", "Document", "Spreadsheet", "Presentation", "Text"][..]),
    ] {
        let objects: Vec<(String, String)> = sqlx::query_as(
            "select v.stored_file, f.file_type from e_drive_file f join e_drive_file_version v on v.tenant_id = f.tenant_id and v.id = f.current_version \
             where f.tenant_id = $1 and f.file_type = any($2) and f.content_type <> $3 and v.stored_file is not null and not f.trashed \
             and not exists (select 1 from drive_derivative d where d.tenant_id = f.tenant_id and d.source::text = v.stored_file and d.kind = $4) limit 20",
        )
        .bind(tenant)
        .bind(types)
        .bind(content::FDOC)
        .bind(kind.name())
        .fetch_all(&mut *tx)
        .await?;
        for (object, _) in objects {
            if let Ok(object) = object.parse::<Uuid>()
                && source(&mut tx, tenant, object).await?.is_some()
            {
                ensure(&mut tx, tenant, object, kind, &json!({}), None, false).await?;
            }
        }
    }
    // U5: on-request variants unused for 30 days (their files go after the commit).
    let evicted: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "delete from drive_derivative where tenant_id = $1 and id in (select id from drive_derivative where tenant_id = $1 and on_request \
         and coalesce(last_used_at, done_at, created_at) < now() - interval '30 days' limit 200) returning id, result_file",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    // U7: requests waiting for a derivative that has finished (an event or a delivery was lost).
    let undelivered: Vec<Uuid> = sqlx::query_scalar(
        "select distinct d.id from e_drive_derivative_request r join drive_derivative d on d.tenant_id = r.tenant_id and d.id::text = r.derivative \
         where r.tenant_id = $1 and r.state in ('Queued', 'Running') and r.created_at < now() - interval '1 minute' and d.state in ('done', 'failed', 'skipped') limit 50",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let ctx = system(k, tenant).await?;
    for (_, file) in evicted {
        if let Some(f) = file {
            let _ = k.remove_file(&ctx, f).await;
        }
    }
    for d in undelivered {
        deliver_all(k, tenant, d).await?;
    }
    Ok(())
}
