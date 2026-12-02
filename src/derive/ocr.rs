//! Text recognition of scanned PDFs (design S7, 2.8): only through the operator's own service, a Tika-compatible server
//! (Apache Tika with Tesseract) on the private network, each scanned PDF's bytes sent to it. Without one, a scan stays
//! found by its name alone.

use super::{Output, Source, Stop};
use ferrum_kernel::{Ctx, Error, Kernel};
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

/// The most pages and bytes sent, and the most of the answer read.
const PAGES: i64 = 200;
const BYTES: i64 = 100 << 20;
const ANSWER: usize = 4 << 20;

/// The service's address (`FERRUM_DRIVE_OCR_URL`, a setting), when the operator set one.
pub(crate) fn url() -> Option<String> {
    ferrum_kernel::env::var("FERRUM_DRIVE_OCR_URL").map(|u| u.trim().to_string()).filter(|u| !u.is_empty())
}

/// The words of a PDF the `text` derivative found to be a scan.
pub(crate) async fn make(k: &Kernel, ctx: &Ctx, source: Uuid, src: &Source) -> Result<Output, Stop> {
    let Some(base) = url() else { return Err(Stop::Skipped("text recognition is not set up".into())) };
    // A sandbox workspace reaches nothing outside.
    if k.outward(ctx.tenant).await.is_err() {
        return Err(Stop::Skipped("text recognition is not available in a sandbox workspace".into()));
    }
    if src.size > BYTES {
        return Err(Stop::Failed(format!("the file is larger than {} MB", BYTES >> 20)));
    }
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let pages: Option<i64> =
        sqlx::query_scalar("select (facts->>'pages')::bigint from drive_derivative where tenant_id = $1 and source = $2 and kind = 'text'")
            .bind(ctx.tenant)
            .bind(source)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    tx.commit().await?;
    if pages.unwrap_or(0) > PAGES {
        return Err(Stop::Failed(format!("more than {PAGES} pages")));
    }
    let (_, _, data) = k.read_file(ctx, source).await?;
    let (client, address) = k.vetted_client(&base, true, Duration::from_secs(600), "ferrum-drive").await?;
    let target = address.join("tika").map_err(|e| Error::internal(e.to_string()))?;
    let mut answer = client
        .put(target)
        .header("Accept", "text/plain")
        .header("X-Tika-PDFOcrStrategy", "ocr_only")
        .body(data)
        .send()
        .await
        .map_err(|e| Stop::Retry(Error::Unavailable(format!("the text recognition service could not be reached: {e}"))))?;
    let status = answer.status();
    if status.is_server_error() {
        return Err(Stop::Retry(Error::Unavailable(format!("the text recognition service answered {status}"))));
    }
    if !status.is_success() {
        return Err(Stop::Failed(format!("the text recognition service answered {status}")));
    }
    // Read as text only, and no more than it should hold.
    let mut text = Vec::new();
    while let Some(piece) = answer.chunk().await.map_err(|e| Stop::Retry(Error::Unavailable(e.to_string())))? {
        text.extend_from_slice(&piece);
        if text.len() > ANSWER {
            text.truncate(ANSWER);
            break;
        }
    }
    let words: String = String::from_utf8_lossy(&text).chars().take(super::MAX_WORDS).collect();
    let _ = src;
    Ok(Output { bytes: words.into_bytes(), content_type: "text/plain".into(), facts: json!({"recognised": true}) })
}
