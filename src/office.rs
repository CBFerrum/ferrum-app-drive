//! Online editing over WOPI (Ferrum docs/plan/spike-s1-collabora.md). An editor server the
//! operator runs (Collabora Online, or ONLYOFFICE Docs in WOPI mode) opens a Drive file with a
//! token bound to the workspace, the file, the user and an expiry. It reads the file here, locks it
//! while it is open and saves each change as a new version, all with the user's own Drive rights.
//!
//! The operator turns it on with `FERRUM_OFFICE_URL` (the editor server as this server reaches it,
//! for `/hosting/discovery`) and `FERRUM_OFFICE_WOPI_URL` (this server as the editor server reaches
//! it). `FERRUM_OFFICE_IPS`, when set, lists the only addresses WOPI calls are accepted from.
//!
//! When the editor publishes a proof key in its discovery, every WOPI call must carry a valid
//! proof signature over its token, URL and time ([`proof_valid`]), so a stolen token alone opens
//! nothing. The stock Collabora image publishes none until a key is mounted (`proof_key`).
//!
//! Browser editors (Ferrum docs/plan/browser-editors.md) run in the person's browser from the
//! editor server (`FERRUM_EDITORS_URL`): the web app downloads the file, hands it to the editor
//! and saves what it returns as a new version through Drive's own endpoints, with the person's
//! rights. Both kinds share one editor lock per file ([`take`]), so only one session edits a
//! file at a time, and every save that does not hold the lock is refused meanwhile ([`hold`]).

use crate::acl::{Grants, Level};
use crate::content;
use crate::files::{self, Content, OnConflict};
use crate::keys;
use crate::tree::{self, Item, Kind};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use ferrum_kernel::vault::Derived;
use ferrum_kernel::{Ctx, Error, Kernel, Result, SiteRequest, SiteResponse, Tx};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// How long a token opens a file for; reopening the editor gets a new one.
const TOKEN_SECONDS: i64 = 10 * 3600;
/// What a person is told when the editor server does not answer: no address, and the file is safe.
pub const NOT_ANSWERING: &str = "The office editor is not answering. Your file is safe in Drive.";
const DISCOVERY_TTL: Duration = Duration::from_secs(600);
const MAX_DISCOVERY: usize = 4 << 20;

struct Config {
    office: String,
    wopi: String,
    ips: Vec<String>,
}

/// The editor server's addresses, as the platform's settings say them (`ferrum_kernel::env`: the environment, else the
/// settings table), read at each use so that a change applies without a restart.
fn config() -> Option<Config> {
    let var = |name: &str| ferrum_kernel::env::var(name).map(|v| v.trim().trim_end_matches('/').to_string()).filter(|v| !v.is_empty());
    Some(Config {
        office: var("FERRUM_OFFICE_URL")?,
        wopi: var("FERRUM_OFFICE_WOPI_URL")?,
        ips: var("FERRUM_OFFICE_IPS").map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default(),
    })
}

/// What an editor server offers: its page per (extension, action), from `/hosting/discovery`.
#[derive(Debug, Default)]
pub struct Discovery {
    actions: BTreeMap<(String, String), String>,
    /// The proof key (modulus, exponent), and the one it replaced.
    proof: Option<(Vec<u8>, Vec<u8>)>,
    old_proof: Option<(Vec<u8>, Vec<u8>)>,
}

impl Discovery {
    pub fn parse(xml: &str) -> Discovery {
        let mut actions = BTreeMap::new();
        let key = |a: &BTreeMap<String, String>, m: &str, e: &str| Some((STANDARD.decode(a.get(m)?).ok()?, STANDARD.decode(a.get(e)?).ok()?));
        let proof = xml.split('<').find_map(|t| t.strip_prefix("proof-key ")).map(attributes);
        for tag in xml.split('<').filter_map(|t| t.strip_prefix("action ")) {
            let a = attributes(tag);
            if let (Some(ext), Some(name), Some(src)) = (a.get("ext"), a.get("name"), a.get("urlsrc")) {
                // Optional Microsoft-style parameters (<ui=UI_LLCC&>) are left out.
                let src = src.split('<').next().unwrap_or_default().to_string();
                actions.entry((ext.to_ascii_lowercase(), name.clone())).or_insert(src);
            }
        }
        Discovery {
            actions,
            proof: proof.as_ref().and_then(|a| key(a, "modulus", "exponent")),
            old_proof: proof.as_ref().and_then(|a| key(a, "oldmodulus", "oldexponent")),
        }
    }

    /// The editor page for files with extension `ext`: editing when wanted and offered, else viewing.
    pub fn page(&self, ext: &str, edit: bool) -> Option<(&'static str, &str)> {
        let get = |action: &'static str| self.actions.get(&(ext.to_string(), action.to_string())).map(|s| (action, s.as_str()));
        if edit { get("edit").or_else(|| get("view")) } else { get("view").or_else(|| get("edit")) }
    }
}

fn attributes(tag: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut rest = tag;
    while let Some(eq) = rest.find("=\"") {
        let key = rest[..eq].rsplit(char::is_whitespace).next().unwrap_or_default().to_string();
        let after = &rest[eq + 2..];
        let Some(end) = after.find('"') else { break };
        let value = after[..end].replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&");
        out.insert(key, value);
        rest = &after[end + 1..];
    }
    out
}

static DISCOVERY: Mutex<Option<(String, Instant, Arc<Discovery>)>> = Mutex::new(None);

async fn discovery(k: &Kernel, cfg: &Config) -> Result<Arc<Discovery>> {
    if let Some((url, at, d)) = DISCOVERY.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && *url == cfg.office
        && at.elapsed() < DISCOVERY_TTL
    {
        return Ok(d.clone());
    }
    // What went wrong (with the editor's internal address) goes to the log, never to a person.
    let unavailable = |e: String| {
        tracing::warn!("the office editor did not answer: {e}");
        Error::Unavailable(NOT_ANSWERING.into())
    };
    let url = format!("{}/hosting/discovery", cfg.office);
    // The operator's own editor server, usually beside Ferrum: private addresses allowed.
    let (client, parsed) = k.vetted_client(&url, true, Duration::from_secs(10), "Ferrum Drive").await.map_err(|e| unavailable(e.to_string()))?;
    let res = client.get(parsed).send().await.map_err(|e| unavailable(e.to_string()))?;
    if !res.status().is_success() {
        return Err(unavailable(format!("{url} answered {}", res.status())));
    }
    let bytes = res.bytes().await.map_err(|e| unavailable(e.to_string()))?;
    if bytes.len() > MAX_DISCOVERY {
        return Err(unavailable("its discovery document is too large".into()));
    }
    let d = Arc::new(Discovery::parse(&String::from_utf8_lossy(&bytes)));
    if d.actions.is_empty() {
        return Err(unavailable(format!("{url} lists no editors")));
    }
    *DISCOVERY.lock().unwrap_or_else(|e| e.into_inner()) = Some((cfg.office.clone(), Instant::now(), d.clone()));
    Ok(d)
}

/// What a WOPI proof signs: the token, the URL in upper case and the time (.NET ticks), each after
/// its length.
fn proof_message(token: &str, url: &str, ticks: i64) -> Vec<u8> {
    let url = url.to_uppercase();
    let mut m = Vec::with_capacity(token.len() + url.len() + 20);
    for part in [token.as_bytes(), url.as_bytes()] {
        m.extend((part.len() as i32).to_be_bytes());
        m.extend(part);
    }
    m.extend(8i32.to_be_bytes());
    m.extend(ticks.to_be_bytes());
    m
}

fn signed_by(key: &(Vec<u8>, Vec<u8>), message: &[u8], proof: &str) -> bool {
    let Ok(sig) = STANDARD.decode(proof.trim()) else { return false };
    ring::signature::RsaPublicKeyComponents { n: &key.0, e: &key.1 }.verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, message, &sig).is_ok()
}

/// Whether a WOPI call comes from the editor (MS-WOPI proof keys). Its `X-WOPI-Proof` must verify
/// with the current key, its `X-WOPI-ProofOld` with the current key, or its `X-WOPI-Proof` with the
/// old one (keys rotate), and its time be within 20 minutes. Editors publishing no key pass.
pub fn proof_valid(d: &Discovery, token: &str, url: &str, ticks: Option<&str>, proof: Option<&str>, proof_old: Option<&str>, now: i64) -> bool {
    let Some(key) = &d.proof else { return true };
    let Some(ticks) = ticks.and_then(|t| t.trim().parse::<i64>().ok()) else { return false };
    if (now - (ticks / 10_000_000 - 62_135_596_800)).abs() > 20 * 60 {
        return false;
    }
    let m = proof_message(token, url, ticks);
    proof.is_some_and(|p| signed_by(key, &m, p) || d.old_proof.as_ref().is_some_and(|old| signed_by(old, &m, p)))
        || proof_old.is_some_and(|p| signed_by(key, &m, p))
}

/// What an editor token signs: the workspace, the file, the user, the expiry and whether it only reads.
fn token_message(tenant: Uuid, file: Uuid, user: Uuid, exp: i64, read_only: bool) -> Vec<u8> {
    let mut m = b"ferrum-drive-wopi:".to_vec();
    for id in [tenant, file, user] {
        m.extend_from_slice(id.as_bytes());
    }
    m.extend_from_slice(&exp.to_be_bytes());
    m.push(u8::from(read_only));
    m
}

/// `<user>.<expiry>.v<n>.<mac>`, or `<user>.<expiry>.r.v<n>.<mac>` for a session that may only read (a preview), signed
/// with the key for editor tokens from version n of Drive's key (`keys.rs`): the workspace and the file are in the URL
/// the token is used with. Whether a session may write is the token's to say, not the person's rights alone: a preview
/// never writes, even for someone who may edit the file.
fn sign(key: &[u8], version: i32, tenant: Uuid, file: Uuid, user: Uuid, exp: i64, read_only: bool) -> String {
    let signed = keys::signed(key, version, &token_message(tenant, file, user, exp, read_only));
    if read_only { format!("{user}.{exp}.r.{signed}") } else { format!("{user}.{exp}.{signed}") }
}

/// An editor token as it reads: whom it was made for, its expiry, whether it only reads, the version of Drive's key
/// that signed it and its MAC.
struct Token {
    user: Uuid,
    exp: i64,
    read_only: bool,
    version: i32,
    mac: Vec<u8>,
}

/// A token, if it is well formed: one that names no version is not.
fn parse(token: &str) -> Option<Token> {
    let parts: Vec<&str> = token.split('.').collect();
    let (user, exp, read_only, v, mac) = match parts.as_slice() {
        [user, exp, v, mac] => (user, exp, false, v, mac),
        [user, exp, "r", v, mac] => (user, exp, true, v, mac),
        _ => return None,
    };
    Some(Token { user: user.parse().ok()?, exp: exp.parse().ok()?, read_only, version: keys::version(v)?, mac: URL_SAFE_NO_PAD.decode(mac).ok()? })
}

/// Whether `t` is signed by `key` for this workspace and file (in constant time).
fn genuine(key: &[u8], tenant: Uuid, file: Uuid, t: &Token) -> bool {
    keys::mac_ok(key, &token_message(tenant, file, t.user, t.exp, t.read_only), &t.mac)
}

/// The user a token was made for and whether it only reads, if it is genuine, for this file and not expired.
async fn verify(k: &Kernel, tenant: Uuid, file: Uuid, token: &str, now: i64) -> Result<Option<(Uuid, bool)>> {
    let Some(t) = parse(token).filter(|t| t.exp > now) else { return Ok(None) };
    let good = keys::at(k, tenant, keys::WOPI, t.version).await?.is_some_and(|key| genuine(key.bytes(), tenant, file, &t));
    Ok(good.then_some((t.user, t.read_only)))
}

fn encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// A WOPI session may edit: Edit access, no check-out by someone else, and no browser editor
/// session holding the file (WOPI sessions share theirs: co-editing).
fn writable(ctx: &Ctx, g: &Grants, item: &Item, held: Option<&Held>) -> bool {
    item.level(g) >= Level::Edit && files::check_lock(ctx, item).is_ok() && !held.is_some_and(Held::browser)
}

/// A browser editor session's lock: this prefix and a random value. WOPI editors choose their own.
const BROWSER: &str = "browser:";
/// How long an editor lock lasts without a refresh.
const LOCK_SECONDS: i64 = 30 * 60;

/// A file's editor lock while it lasts, and who took it.
pub struct Held {
    lock: String,
    holder: Option<String>,
}

impl Held {
    fn browser(&self) -> bool {
        self.lock.starts_with(BROWSER)
    }

    /// A WebDAV client's lock (src/dav.rs): the same row, so the editors and WebDAV exclude each other.
    fn dav(&self) -> bool {
        self.lock.starts_with("dav:")
    }

    /// Where the file is being edited, for people: in a browser editor or in the online editor.
    fn place(&self) -> &'static str {
        if self.browser() {
            "browser"
        } else if self.dav() {
            "webdav"
        } else {
            "online"
        }
    }
}

async fn held(tx: &mut Tx, tenant: Uuid, file: Uuid) -> Result<Option<Held>> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("select lock, holder from drive_wopi_lock where tenant_id = $1 and file = $2 and expires_at > now()")
            .bind(tenant)
            .bind(file)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(row.map(|(lock, holder)| Held { lock, holder }))
}

fn being_edited(file: &Item, h: &Held) -> Error {
    let who = h.holder.as_deref().unwrap_or("someone");
    let place = if h.browser() {
        "a browser editor"
    } else if h.dav() {
        "a WebDAV client"
    } else {
        "the online editor"
    };
    Error::Conflict(format!("'{}' is being edited by {who} in {place}; it can be changed once they close it", file.name))
}

/// Takes the file's editor lock for `lock` for another 30 minutes: when it is free or lapsed, or
/// already `lock`; with `take_over`, also from the same person's other browser editor session.
/// False when another session holds it. One statement, so two sessions cannot both take it.
async fn take(tx: &mut Tx, ctx: &Ctx, file: Uuid, lock: &str, take_over: bool) -> Result<bool> {
    let taken: Option<String> = sqlx::query_scalar(
        "insert into drive_wopi_lock (tenant_id, file, lock, holder, expires_at) values ($1, $2, $3, $4, now() + make_interval(secs => $5)) \
         on conflict (tenant_id, file) do update set lock = excluded.lock, holder = excluded.holder, expires_at = excluded.expires_at \
         where drive_wopi_lock.lock = excluded.lock or drive_wopi_lock.expires_at <= now() \
            or ($6 and drive_wopi_lock.lock like 'browser:%' and drive_wopi_lock.holder = excluded.holder) \
         returning lock",
    )
    .bind(ctx.tenant)
    .bind(file)
    .bind(lock)
    .bind(files::actor(ctx))
    .bind(LOCK_SECONDS as f64)
    .bind(take_over)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(taken.is_some())
}

/// Refuses a save that does not hold the file's editor lock while an editor session holds it.
pub async fn check_editor_lock(tx: &mut Tx, tenant: Uuid, file: &Item, presented: Option<&str>) -> Result<()> {
    match held(tx, tenant, file.id).await? {
        Some(h) if presented != Some(h.lock.as_str()) => Err(being_edited(file, &h)),
        _ => Ok(()),
    }
}

/// [`check_editor_lock`] as a save commits, under the file's tree lock. A browser editor session
/// whose lock lapsed (a laptop asleep) takes it back, unless another session took it meanwhile;
/// the save's `base` version then tells whether the file changed in between.
pub async fn hold(tx: &mut Tx, ctx: &Ctx, file: &Item, presented: Option<&str>) -> Result<()> {
    match presented {
        Some(lock) if lock.starts_with(BROWSER) => {
            if take(tx, ctx, file.id, lock, false).await? {
                return Ok(());
            }
            match held(tx, ctx.tenant, file.id).await? {
                Some(h) => Err(being_edited(file, &h)),
                None => Err(Error::Unavailable("the file's editor lock is changing; try again".into())),
            }
        }
        _ => check_editor_lock(tx, ctx.tenant, file, presented).await,
    }
}

/// `GET /api/app/drive/editors`: the kinds of editor this server runs: the online editor
/// (`FERRUM_OFFICE_URL`, `FERRUM_OFFICE_WOPI_URL`) and browser editors (`FERRUM_EDITORS_URL`).
pub fn available() -> Value {
    json!({"online": config().is_some(), "browser": editors_url().is_some()})
}

/// The editor server for browser editors, as browsers reach it (`FERRUM_EDITORS_URL`).
fn editors_url() -> Option<String> {
    let url = ferrum_kernel::env::var("FERRUM_EDITORS_URL")?.trim().trim_end_matches('/').to_string();
    (url.starts_with("https://") || url.starts_with("http://")).then_some(url)
}

/// `POST /api/app/drive/editor/{file}?kind=browser` (`action=view` to only read; `take_over` to
/// move the caller's own browser editor session here; `session`, the page's own random key, so
/// that the same page launching again gets its own lock back): a session in a browser editor, as
/// `{kind, url, name, folder, size, version, action, lock, lock_seconds, held_by, held_in, author}`.
/// Editing takes the file's editor lock; without Edit access, with the file checked out by
/// someone else, or with another session holding the lock, it opens read-only (`action: view`)
/// and says who holds it (`held_in`: `browser`, `online` or `checkout`).
pub async fn launch_browser(k: &Kernel, ctx: &Ctx, file: Uuid, want_edit: bool, take_over: bool, session: Option<&str>) -> Result<Value> {
    let session = session.filter(|s| (16..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let url = editors_url().ok_or_else(|| Error::Unavailable("browser editors are not set up on this server (FERRUM_EDITORS_URL)".into()))?;
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let g = Grants::load(&mut tx, ctx).await?;
    let item = tree::open_kind(&mut tx, ctx, &g, Kind::File, file, Level::View, false).await?;
    let (mut lock, mut held_by, mut held_in) = (None, None, None);
    if want_edit && item.level(&g) >= Level::Edit {
        if files::check_lock(ctx, &item).is_err() {
            (held_by, held_in) = (item.locked_by.clone(), Some("checkout"));
        } else {
            let mine = match session {
                Some(key) => format!("{BROWSER}{}", key.to_ascii_lowercase()),
                None => format!("{BROWSER}{}", Uuid::new_v4().simple()),
            };
            if take(&mut tx, ctx, file, &mine, take_over).await? {
                lock = Some(mine);
            } else if let Some(h) = held(&mut tx, ctx.tenant, file).await? {
                (held_by, held_in) = (h.holder.clone(), Some(h.place()));
            }
        }
    }
    let action = if lock.is_some() { "edit" } else { "view" };
    tree::log(&mut tx, ctx, &item, "Open in browser editor", json!({"action": action})).await?;
    tx.commit().await?;
    Ok(json!({
        "kind": "browser",
        "url": format!("{url}/relay.html"),
        "name": item.name,
        "folder": item.parent,
        "size": item.size,
        "version": item.version_no,
        "action": action,
        "lock": lock,
        "lock_seconds": LOCK_SECONDS,
        "held_by": held_by,
        "held_in": held_in,
        "author": ctx.full_name,
    }))
}

/// `POST /api/app/drive/editor/{file}/lock?lock=…&op=refresh|release`: keeps a browser editor
/// session's lock for another 30 minutes (taking it back if it lapsed and nobody else took it),
/// or ends it. Refreshing needs Edit access still; releasing is always allowed.
pub async fn editor_lock(ctx: &Ctx, tx: &mut Tx, g: &Grants, p: &crate::ops::Params<'_>) -> Result<Value> {
    let file = p.req_uuid("file")?;
    let lock = p.req("lock")?;
    if !lock.starts_with(BROWSER) || lock.len() > 80 {
        return Err(Error::field("lock", "is not a browser editor lock"));
    }
    Ok(match p.req("op")? {
        "release" => {
            sqlx::query("delete from drive_wopi_lock where tenant_id = $1 and file = $2 and lock = $3")
                .bind(ctx.tenant)
                .bind(file)
                .bind(lock)
                .execute(&mut **tx)
                .await?;
            json!({"released": true})
        }
        "refresh" => {
            let item = tree::open_kind(tx, ctx, g, Kind::File, file, Level::Edit, false).await?;
            if !take(tx, ctx, file, lock, false).await? {
                let h = held(tx, ctx.tenant, file).await?;
                return Err(h.map_or_else(|| Error::Unavailable("the file's editor lock is changing; try again".into()), |h| being_edited(&item, &h)));
            }
            json!({"lock_seconds": LOCK_SECONDS})
        }
        _ => return Err(Error::field("op", "must be refresh or release")),
    })
}

/// `POST /api/app/drive/editor/{file}` (`action=view` to only read): the editor page for the file
/// and the token to post to it, as `{url, access_token, access_token_ttl, name, action}`.
pub async fn launch(k: &Kernel, ctx: &Ctx, file: Uuid, want_edit: bool, theme: Option<&str>, lang: Option<&str>) -> Result<Value> {
    let cfg = config().ok_or_else(|| Error::Unavailable("online editing is not set up on this server (FERRUM_OFFICE_URL, FERRUM_OFFICE_WOPI_URL)".into()))?;
    let d = discovery(k, &cfg).await?;
    // Taken before the transaction: the vault answers on a connection of its own.
    let key = keys::current(k, ctx.tenant, keys::WOPI).await?;
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let g = Grants::load(&mut tx, ctx).await?;
    let item = tree::open_kind(&mut tx, ctx, &g, Kind::File, file, Level::View, false).await?;
    let ext = item.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let h = held(&mut tx, ctx.tenant, file).await?;
    let (action, page) = d
        .page(&ext, want_edit && writable(ctx, &g, &item, h.as_ref()))
        .ok_or_else(|| Error::invalid(format!("{} cannot be opened in the editor", item.name)))?;
    let exp = chrono::Utc::now().timestamp() + TOKEN_SECONDS;
    // A session opened to look (the view action) is bound to look: its token cannot write.
    let token = sign(key.bytes(), key.version(), ctx.tenant, file, ctx.user, exp, action == "view");
    tree::log(&mut tx, ctx, &item, "Open online", json!({"action": action})).await?;
    tx.commit().await?;
    let mut sys = k.db.system_tx().await?;
    let slug: String = sqlx::query_scalar("select slug from tenant where id = $1").bind(ctx.tenant).fetch_one(&mut *sys).await?;
    sys.commit().await?;
    let src = format!("{}/api/site/{slug}/drive/wopi/files/{file}", cfg.wopi);
    let sep = if page.ends_with('?') || page.ends_with('&') {
        ""
    } else if page.contains('?') {
        "&"
    } else {
        "?"
    };
    // Collabora shows its close and version history buttons when asked; they post to the web app,
    // which answers them (C2, as in `check_file_info`).
    let collabora = page.contains("/cool.html") || page.contains("/loleaflet.html");
    let buttons = if collabora && web_origin(k.settings.public_url.as_deref()).is_some() { "closebutton=1&revisionhistory=1&" } else { "" };
    let look = if collabora { ui_params(theme, lang) } else { String::new() };
    Ok(json!({
        "url": format!("{page}{sep}{buttons}{look}WOPISrc={}", encode(&src)),
        "access_token": token,
        "access_token_ttl": exp * 1000,
        "name": item.name,
        "action": action,
    }))
}

/// The editor's look, as Collabora takes it on its address: `ui_defaults=UITheme=dark|light` (the editor's own
/// chrome and its grid: without it Collabora follows the browser's colour scheme, not Ferrum's), `ui_theme` (the
/// dialogs it opens in frames) and `lang=<tag>`, each only when it is a value the editor understands (a made-up
/// one is left out, not passed on). Collabora 26.04 has no message to change the theme of an open editor: a
/// change of theme opens the session again with the new address.
pub fn ui_params(theme: Option<&str>, lang: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(t) = theme.filter(|t| matches!(*t, "dark" | "light")) {
        out.push_str(&format!("ui_defaults=UITheme%3D{t}&ui_theme={t}&"));
    }
    if let Some(l) = lang.filter(|l| (2..=12).contains(&l.len()) && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
        out.push_str(&format!("lang={}&", l.replace('_', "-")));
    }
    out
}

fn status(code: u16) -> SiteResponse {
    SiteResponse { status: code, content_type: "text/plain".into(), headers: vec![], body: vec![] }
}

fn conflict(current: Option<&str>, reason: &str) -> SiteResponse {
    let mut r = status(409);
    r.headers = vec![("X-WOPI-Lock".into(), current.unwrap_or_default().into()), ("X-WOPI-LockFailureReason".into(), reason.into())];
    r
}

/// `/api/site/{tenant}/drive/wopi/files/{file}[/contents]`, called by the editor server.
pub async fn wopi(k: &Kernel, req: &SiteRequest, path: &[&str]) -> Result<SiteResponse> {
    let Some(cfg) = config() else { return Ok(status(404)) };
    if !cfg.ips.is_empty() && !cfg.ips.contains(&req.client_ip) {
        return Ok(status(403));
    }
    let (file, contents) = match path {
        ["wopi", "files", id] => (*id, false),
        ["wopi", "files", id, "contents"] => (*id, true),
        _ => return Ok(status(404)),
    };
    let Ok(file) = file.parse::<Uuid>() else { return Ok(status(404)) };
    let token = req.query.get("access_token").and_then(Value::as_str).unwrap_or_default();
    let now = chrono::Utc::now().timestamp();
    let Some((user, read_only)) = verify(k, req.tenant, file, token, now).await? else { return Ok(status(401)) };
    let header = |name: &str| req.headers.get(name).and_then(Value::as_str);
    // The URL as the editor called it: this server's address for it, then the path and query
    // exactly as received (the server passes them as x-ferrum-uri).
    let url = format!("{}{}", cfg.wopi, header("x-ferrum-uri").unwrap_or_default());
    let d = discovery(k, &cfg).await?;
    if !proof_valid(&d, token, &url, header("x-wopi-timestamp"), header("x-wopi-proof"), header("x-wopi-proofold"), now) {
        tracing::warn!(tenant = %req.tenant, %file, "WOPI call refused: no valid proof signature");
        return Ok(status(500));
    }
    // A deactivated person's tokens stop working with their account.
    let Ok(ctx) = k.load_ctx(req.tenant, user, None, format!("wopi-{}", Uuid::now_v7())).await else { return Ok(status(401)) };
    let op = header("x-wopi-override").unwrap_or_default();
    // Save As signs a token for the file it makes: the key is taken before the transaction, as `launch` takes it.
    let key = if op == "PUT_RELATIVE" { Some(keys::current(k, req.tenant, keys::WOPI).await?) } else { None };
    let mut tx = k.db.tenant_tx(req.tenant).await?;
    let g = Grants::load(&mut tx, &ctx).await?;
    let out = match (req.method.as_str(), contents, op) {
        ("GET", false, _) => check_file_info(k, &mut tx, &ctx, &g, file, read_only).await,
        ("GET", true, _) => get_file(k, &mut tx, &ctx, &g, file).await,
        // A session that only reads writes nothing and takes no lock.
        ("POST", _, "PUT" | "PUT_RELATIVE" | "LOCK" | "UNLOCK" | "REFRESH_LOCK" | "UNLOCK_AND_RELOCK") if read_only => Ok(status(401)),
        ("POST", true, "PUT") => put_file(k, &mut tx, &ctx, &g, file, req).await,
        ("POST", false, "PUT_RELATIVE") => match &key {
            Some(key) => put_relative(k, &mut tx, &ctx, &g, file, req, key, &cfg.wopi).await,
            None => Ok(status(500)),
        },
        ("POST", false, op) => lock(&mut tx, &ctx, &g, file, op, header("x-wopi-lock"), header("x-wopi-oldlock")).await,
        _ => Ok(status(501)),
    };
    match out {
        Ok(r) => {
            tx.commit().await?;
            Ok(r)
        }
        // Files a person may not see answer as missing ones do.
        Err(Error::NotFound(_) | Error::Forbidden(_)) => Ok(status(404)),
        Err(Error::Conflict(m)) => Ok(conflict(None, &m)),
        Err(e @ (Error::Invalid(_) | Error::Validation(_))) => Ok(SiteResponse::text(400, "text/plain", e.to_string())),
        Err(e) => Err(e),
    }
}

/// The web app's origin (the scheme, host and port of `PUBLIC_URL`): the page the editor runs in,
/// which it may send messages to.
pub(crate) fn web_origin(public_url: Option<&str>) -> Option<String> {
    let (scheme, rest) = public_url?.trim().split_once("://")?;
    let host = rest.split(['/', '?', '#']).next().filter(|h| !h.is_empty())?;
    matches!(scheme, "http" | "https").then(|| format!("{scheme}://{host}"))
}

async fn check_file_info(k: &Kernel, tx: &mut Tx, ctx: &Ctx, g: &Grants, file: Uuid, read_only: bool) -> Result<SiteResponse> {
    let item = tree::open_kind(tx, ctx, g, Kind::File, file, Level::View, false).await?;
    let h = held(tx, ctx.tenant, file).await?;
    let can_write = !read_only && writable(ctx, g, &item, h.as_ref());
    // Save As writes beside the file: for whoever may add files to its folder.
    let beside = match item.parent {
        Some(folder) if !read_only => tree::open_kind(tx, ctx, g, Kind::Folder, folder, Level::Edit, false).await.is_ok(),
        _ => false,
    };
    let mut info = json!({
            "BaseFileName": item.name,
            "Size": item.size,
            "Version": item.version_no.to_string(),
            "LastModifiedTime": item.modified_at.to_rfc3339(),
            "OwnerId": item.owner.clone().unwrap_or_else(|| "team".into()),
            "UserId": ctx.user.to_string(),
            "UserFriendlyName": ctx.full_name,
            "UserCanWrite": can_write,
            "ReadOnly": !can_write,
            "SupportsLocks": true,
            "SupportsGetLock": true,
            "SupportsUpdate": true,
            "SupportsRename": false,
            "UserCanRename": false,
            "UserCanNotWriteRelative": !beside,
            "UserExtraInfo": {"mail": ctx.email},
    });
    // The web app hears from the editor (Ferrum docs/plan/collaboration.md, C2): who joins and
    // leaves (Collabora's View_Added and View_Removed), and its Share, version history and Close
    // buttons, which open Drive's own panels instead (UI_Share or UI_Sharing, UI_FileVersions,
    // UI_Close). Without the app's origin the editor keeps its own.
    if let Some(origin) = web_origin(k.settings.public_url.as_deref()) {
        for (key, value) in [
            ("PostMessageOrigin", json!(origin)),
            // Drive's own header holds Share and the people in the file: the editor's are hidden.
            ("EnableShare", json!(false)),
            ("FileSharingPostMessage", json!(false)),
            ("HideUserList", json!("desktop,tablet,mobile")),
            ("FileVersionPostMessage", json!(true)),
            ("ClosePostMessage", json!(true)),
        ] {
            info[key] = value;
        }
    }
    Ok(SiteResponse::json(200, &info))
}

async fn get_file(k: &Kernel, tx: &mut Tx, ctx: &Ctx, g: &Grants, file: Uuid) -> Result<SiteResponse> {
    let d = files::prepare_download(tx, ctx, g, file, None).await?;
    let body = files::read(k, ctx, d.object).await?;
    files::logged(tx, ctx, &d).await?;
    Ok(SiteResponse { status: 200, content_type: "application/octet-stream".into(), headers: vec![("X-WOPI-ItemVersion".into(), d.version.to_string())], body })
}

async fn current_lock(tx: &mut Tx, tenant: Uuid, file: Uuid) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("select lock from drive_wopi_lock where tenant_id = $1 and file = $2 and expires_at > now()")
        .bind(tenant)
        .bind(file)
        .fetch_optional(&mut **tx)
        .await?)
}

async fn set_lock(tx: &mut Tx, ctx: &Ctx, file: Uuid, lock: &str) -> Result<()> {
    // WOPI locks lapse after 30 minutes without a RefreshLock.
    sqlx::query(
        "insert into drive_wopi_lock (tenant_id, file, lock, holder, expires_at) values ($1, $2, $3, $4, now() + make_interval(secs => $5)) \
         on conflict (tenant_id, file) do update set lock = excluded.lock, holder = excluded.holder, expires_at = excluded.expires_at",
    )
    .bind(ctx.tenant)
    .bind(file)
    .bind(lock)
    .bind(files::actor(ctx))
    .bind(LOCK_SECONDS as f64)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn put_file(k: &Kernel, tx: &mut Tx, ctx: &Ctx, g: &Grants, file: Uuid, req: &SiteRequest) -> Result<SiteResponse> {
    let item = tree::open_kind(tx, ctx, g, Kind::File, file, Level::Edit, false).await?;
    let current = current_lock(tx, ctx.tenant, file).await?;
    let given = req.headers.get("x-wopi-lock").and_then(Value::as_str);
    match current.as_deref() {
        Some(cur) if given != Some(cur) => return Ok(conflict(Some(cur), "locked by another editor session")),
        // WOPI: a file with content is saved only by the session holding its lock.
        None if item.size > 0 => return Ok(conflict(None, "not locked")),
        _ => {}
    }
    let flag = |name: &str| req.headers.get(name).and_then(Value::as_str) == Some("true");
    let comment = if flag("x-cool-wopi-isautosave") {
        "Autosaved online"
    } else if flag("x-cool-wopi-isexitsave") {
        "Saved online on closing"
    } else {
        "Saved online"
    };
    let expect = files::Expect { lock: given, base: None };
    let saved = files::upload_version(k, ctx, tx, g, file, &Content::new(&item.name, &req.body), Some(comment), false, expect).await?;
    let version = saved.get("version").and_then(Value::as_i64).unwrap_or(item.version_no + 1);
    let mut r = SiteResponse::json(200, &json!({"LastModifiedTime": crate::now()}));
    r.headers.push(("X-WOPI-ItemVersion".into(), version.to_string()));
    Ok(r)
}

/// `PutRelativeFile` (MS-WOPI): the editor's Save As, Save a copy and Export as. The body becomes a new file in the open
/// file's folder, for whoever may add files there (`files::upload`: the name, Edit on the folder, the size limit and the
/// quota, charged to the folder's payer). A suggested name (`X-WOPI-SuggestedTarget`) may be changed: one starting with
/// `.` is the open file's name with that extension, a taken one is numbered. A relative name (`X-WOPI-RelativeTarget`)
/// is kept: a taken one is refused (409) unless overwriting it is asked for (`X-WOPI-OverwriteRelativeTarget`), which
/// adds a version to that file. Both names come in UTF-7. The answer names the file and gives the editor a token for it
/// alone.
async fn put_relative(k: &Kernel, tx: &mut Tx, ctx: &Ctx, g: &Grants, file: Uuid, req: &SiteRequest, key: &Derived, wopi: &str) -> Result<SiteResponse> {
    let src = tree::open_kind(tx, ctx, g, Kind::File, file, Level::View, false).await?;
    let Some(folder) = src.parent else { return Ok(status(501)) };
    let header = |name: &str| req.headers.get(name).and_then(Value::as_str);
    let (target, suggested) = match (header("x-wopi-suggestedtarget"), header("x-wopi-relativetarget")) {
        (Some(_), Some(_)) => return Ok(status(501)),
        (Some(t), None) => (t, true),
        (None, Some(t)) => (t, false),
        (None, None) => return Ok(status(400)),
    };
    let Some(target) = utf7(target) else { return Ok(status(400)) };
    let name = if suggested && target.starts_with('.') { format!("{}{target}", content::stem(&src.name, false)) } else { target };
    let on = match (suggested, header("x-wopi-overwriterelativetarget")) {
        (true, _) => OnConflict::KeepBoth,
        (false, Some(o)) if o.eq_ignore_ascii_case("true") => OnConflict::Replace,
        (false, _) => OnConflict::Fail,
    };
    let made = files::upload(k, ctx, tx, g, folder, &Content::new(&name, &req.body), on, Some("Saved as a copy online")).await?;
    let new: Uuid = made["id"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| Error::internal("a saved copy has no id"))?;
    let token = sign(key.bytes(), key.version(), ctx.tenant, new, ctx.user, chrono::Utc::now().timestamp() + TOKEN_SECONDS, false);
    let slug: String = sqlx::query_scalar("select slug from tenant where id = $1").bind(ctx.tenant).fetch_one(&mut **tx).await?;
    let mut out = json!({"Name": made["name"], "Url": format!("{wopi}/api/site/{slug}/drive/wopi/files/{new}?access_token={}", encode(&token))});
    if let Some(origin) = web_origin(k.settings.public_url.as_deref()) {
        out["HostEditUrl"] = json!(format!("{origin}/drive/item/{new}"));
        out["HostViewUrl"] = out["HostEditUrl"].clone();
    }
    Ok(SiteResponse::json(200, &out))
}

/// A name as WOPI sends it in a header: UTF-7 (RFC 2152). `+-` is `+`; `+` starts a run of base64 (UTF-16, big-endian)
/// that ends at the first character outside base64, a `-` there being dropped. `None` when a run is not whole UTF-16 or
/// leaves bits that are not zero.
fn utf7(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("+-") {
            out.push('+');
            rest = after;
        } else if let Some(after) = rest.strip_prefix('+') {
            let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '+' || c == '/')).unwrap_or(after.len());
            let mut bytes = STANDARD_NO_PAD.decode(&after[..end]).ok()?;
            if bytes.len() % 2 == 1 && bytes.pop() != Some(0) {
                return None;
            }
            let units: Vec<u16> = bytes.chunks(2).map(|p| u16::from_be_bytes([p[0], p[1]])).collect();
            out.push_str(&String::from_utf16(&units).ok()?);
            rest = after[end..].strip_prefix('-').unwrap_or(&after[end..]);
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    Some(out)
}

async fn lock(tx: &mut Tx, ctx: &Ctx, g: &Grants, file: Uuid, op: &str, given: Option<&str>, old: Option<&str>) -> Result<SiteResponse> {
    let level = if op == "GET_LOCK" { Level::View } else { Level::Edit };
    tree::open_kind(tx, ctx, g, Kind::File, file, level, false).await?;
    let current = current_lock(tx, ctx.tenant, file).await?;
    let cur = current.as_deref();
    let tenant = ctx.tenant;
    match (op, given) {
        ("GET_LOCK", _) => {
            let mut r = status(200);
            r.headers.push(("X-WOPI-Lock".into(), cur.unwrap_or_default().into()));
            Ok(r)
        }
        (_, None) | (_, Some("")) => Ok(status(400)),
        ("LOCK", Some(lock)) if lock.len() > 1024 => Ok(status(400)),
        // UnlockAndRelock: the old lock must be the current one.
        ("LOCK", Some(lock)) if old.is_some() => {
            if cur != old {
                return Ok(conflict(cur, "the old lock is not the current one"));
            }
            set_lock(tx, ctx, file, lock).await?;
            Ok(status(200))
        }
        ("LOCK", Some(lock)) => match cur {
            Some(c) if c != lock => Ok(conflict(cur, "locked by another editor session")),
            _ => {
                set_lock(tx, ctx, file, lock).await?;
                Ok(status(200))
            }
        },
        ("REFRESH_LOCK", Some(lock)) if cur == Some(lock) => {
            set_lock(tx, ctx, file, lock).await?;
            Ok(status(200))
        }
        ("UNLOCK", Some(lock)) if cur == Some(lock) => {
            sqlx::query("delete from drive_wopi_lock where tenant_id = $1 and file = $2").bind(tenant).bind(file).execute(&mut **tx).await?;
            Ok(status(200))
        }
        ("REFRESH_LOCK" | "UNLOCK", _) => Ok(conflict(cur, "the lock is not the current one")),
        _ => Ok(status(501)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_the_editor_are_utf7() {
        assert_eq!(utf7("plan.docx").as_deref(), Some("plan.docx"));
        assert_eq!(utf7("+AOk-").as_deref(), Some("\u{e9}"));
        assert_eq!(utf7("Report +AOk-t+AOk-.pptx").as_deref(), Some("Report \u{e9}t\u{e9}.pptx"));
        assert_eq!(utf7("a+-b").as_deref(), Some("a+b"));
        assert_eq!(utf7("+ZeVnLIqe-.docx").as_deref(), Some("\u{65e5}\u{672c}\u{8a9e}.docx"));
        assert_eq!(utf7("+AOl-"), None, "bits left over that are not zero");
        assert_eq!(utf7("+Z-"), None, "not a whole character");
    }

    #[test]
    fn the_editor_is_given_the_look_it_understands_and_nothing_else() {
        assert_eq!(ui_params(Some("dark"), Some("ar")), "ui_defaults=UITheme%3Ddark&ui_theme=dark&lang=ar&");
        assert_eq!(ui_params(Some("light"), Some("pt_BR")), "ui_defaults=UITheme%3Dlight&ui_theme=light&lang=pt-BR&");
        // Anything else is left out, so nothing a page makes up reaches the editor's address.
        assert_eq!(ui_params(Some("blue&x=1"), Some("en&evil=1")), "");
        assert_eq!(ui_params(None, Some("x")), "");
        assert!(!NOT_ANSWERING.contains("http") && NOT_ANSWERING.contains("safe in Drive"));
    }

    #[test]
    fn the_editor_posts_to_the_web_apps_origin() {
        assert_eq!(web_origin(Some("https://erp.acme.test/app/")), Some("https://erp.acme.test".into()));
        assert_eq!(web_origin(Some(" http://localhost:5175 ")), Some("http://localhost:5175".into()));
        assert_eq!(web_origin(Some("ftp://x.test")), None);
        assert_eq!(web_origin(Some("erp.acme.test")), None);
        assert_eq!(web_origin(None), None);
    }

    const COLLABORA: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<wopi-discovery><net-zone name="external-http">
<app favIconUrl="http://office:9980/browser/42745e44dd/images/x-office-document.svg" name="writer">
<action default="true" ext="docx" name="edit" urlsrc="http://office:9980/browser/42745e44dd/cool.html?"/>
<action ext="odt" name="edit" urlsrc="http://office:9980/browser/42745e44dd/cool.html?"/>
</app>
<app name="Microsoft-style"><action ext="pdf" name="view" urlsrc="https://ms.example/wv/wordviewerframe.aspx?&lt;ui=UI_LLCC&amp;&gt;&amp;embed=1"/></app>
</net-zone></wopi-discovery>"#;

    #[test]
    fn discovery_pages() {
        let d = Discovery::parse(COLLABORA);
        assert_eq!(d.page("docx", true), Some(("edit", "http://office:9980/browser/42745e44dd/cool.html?")));
        assert_eq!(d.page("docx", false), Some(("edit", "http://office:9980/browser/42745e44dd/cool.html?")), "no view action: the editor");
        assert_eq!(d.page("pdf", true), Some(("view", "https://ms.example/wv/wordviewerframe.aspx?")), "placeholders dropped, entities read");
        assert_eq!(d.page("png", true), None);
    }

    // Two 2048-bit RSA keys and their signatures over one proof (made with OpenSSL).
    const CUR_MODULUS: &str = "njVeFnIdgNoAytImKQjZ4cPy6oUT3dowSkpC3TBz43stPyniV5X8AO2cWtd+WylbAJ/wI9Bm8UWrPCRCbxzO0QLjiNGsJ+LUEawou9/FY6BYFAdb4IqdDusp5ErsEY3x5yDO35rJ9cwqfbehtT1L2KY0ra5D064CazxvagsijqJC8Lq8l62+EE50EtXY4RdK8ApQ/yoIPmU+pRoaAzVQecrv8/l1uVMV+Rw+Yb0SJxZ27GrZuqCoO6TZF/7mdjk9wOkfCf5w0FtYmp9YAxRR/nLklIYbVp5IdCpav4eMW0SWK64R7Rq1bcMhjqOJ2mH+2cU8ZIdxa3pZGdcWkiDIHw==";
    const CUR_SIG: &str = "MgIcG0cWRXKCbSqaY+O/qGeArj1UDho3zP3kOGknP6ou8ocAe6uwdZ9xSqt4Ew4fa2KXNz2C8JGGulnAPMwHuHyuZECWVxbRlQRkXzvOgHGWqlsWBttkjXSwExOaSzlMfPepj9T328CYDWJfHg0XNP+32gBNKGRgsR/1l3yCCni3rCli8eeeKDYWiKIiheBPToIHjH2WVOIv9OWB4Lt5T6Yd+VJ4Tmocl9KMy++Y098d1bQNVjzGSvGndsqMPVDyrWPNb90aaDoha28v0ED2De882aV2vXQzRI92ldc8PzdqmzOGu+hekjtMtxVjeLC6/sRmubF9NzxsbnKZ4O90uw==";
    const OLD_MODULUS: &str = "iFcN/qJXDtMHwCgfpGVAu/Nwp3S2VCbSrJglOgm9evly7pdAZTuwG+dtVI4NFDYmfsnL328MBCvXBzjL+Du0iMNvvvKH5D914IoutQHweChsxgP8sY94vLvEUHRQQSai7AYI7Ui9kZmHQEu5akWfeJuNwRmhFlDxXG0wpAk1pGijad2PHSLK9nl4KcPA+IrZgfhm9hmDJixqOzwyEdyaZGLLSwCTDdLJH+ZhsVB6NhIN00EIQU5I97zIymQ/opNvF1ymnt6rJw6RowyBVrq6cSuZ7ywdkRzG+7w/rntP/6CAbHW5bZhrPzDa9ZpkX0kxEeoCfB9dWZ1SJX+9Gu2sUw==";
    const OLD_SIG: &str = "ZhUSpfQan+AwruBo6Mi/m6/QybudX+ty7El1MwEceC3ITfN9nwXR1xDqMG+gj96AC3Xh6H5xVWL52KIXEhfA5HX+uhWXjjyq9ahh+YQMF+waw8RbILUA66WO0c38wJooySoJw9smNTDyLyjPOqMcuDe17ff/9Mro650I0N7oOZsHxrA4FEEqr1gCHgZJSvGFvP5tNdI/UB1aRCtmRAdGxQTRf74u3+JO5kGt41x4bX3x7Q6RcsUGQC3WvwDZyIQTyvJV1WD/dG1fU6mhKvS4nNHQYP8MQ8cFcqgxxKWGAL30c/QF4Qw+zHdwhYWG89LZiDJ1qsGRRXz5W+EX/xlefA==";
    const URL: &str = "http://ferrum.test/api/site/acme/drive/wopi/files/0190f2b4-0000-7000-8000-000000000001?access_token=tok";
    const TICKS: &str = "638655000000000000";
    const AT: i64 = 1_729_903_200; // TICKS as Unix time

    #[test]
    fn proofs_are_checked_when_the_editor_publishes_a_key() {
        let xml = |old: bool| {
            let old = if old { format!(r#" oldmodulus="{OLD_MODULUS}" oldexponent="AQAB""#) } else { String::new() };
            format!(r#"<wopi-discovery><proof-key value="x" modulus="{CUR_MODULUS}" exponent="AQAB"{old}/>{COLLABORA}</wopi-discovery>"#)
        };
        let d = Discovery::parse(&xml(true));
        assert!(d.page("docx", true).is_some());
        let ok = |d: &Discovery, url: &str, proof: Option<&str>, old: Option<&str>, now: i64| proof_valid(d, "tok", url, Some(TICKS), proof, old, now);
        assert!(ok(&d, URL, Some(CUR_SIG), None, AT + 60));
        assert!(ok(&d, &URL.to_uppercase(), Some(CUR_SIG), None, AT), "the URL is compared in upper case");
        assert!(ok(&d, URL, Some(OLD_SIG), None, AT), "signed with the old key during a rotation");
        assert!(ok(&d, URL, Some("bad"), Some(CUR_SIG), AT), "the proof made with the previous key");
        assert!(!ok(&d, URL, None, None, AT), "a key is published: unsigned calls fail");
        assert!(!ok(&d, &URL.replace("tok", "other"), Some(CUR_SIG), None, AT), "another URL");
        assert!(!ok(&d, URL, Some(CUR_SIG), None, AT + 21 * 60), "too old");
        assert!(!proof_valid(&d, "other", URL, Some(TICKS), Some(CUR_SIG), None, AT), "another token");
        assert!(!proof_valid(&d, "tok", URL, None, Some(CUR_SIG), None, AT), "no time");
        let no_old = Discovery::parse(&xml(false));
        assert!(!ok(&no_old, URL, Some(OLD_SIG), None, AT), "the old key is no longer published");
        assert!(proof_valid(&Discovery::parse(COLLABORA), "tok", URL, None, None, None, AT), "no key published: nothing to check");
    }

    /// What `verify` says of a token signed with version 1 of `key`'s source.
    fn check(key: &[u8], t: Uuid, f: Uuid, token: &str, now: i64) -> Option<(Uuid, bool)> {
        parse(token).filter(|p| p.exp > now && p.version == 1 && genuine(key, t, f, p)).map(|p| (p.user, p.read_only))
    }

    #[test]
    fn tokens_are_bound_to_workspace_file_user_and_time() {
        let key = [7u8; 32];
        let (t, f, u) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let token = sign(&key, 1, t, f, u, 1_000, false);
        assert!(token.starts_with(&format!("{u}.1000.v1.")), "{token}");
        assert_eq!(check(&key, t, f, &token, 999), Some((u, false)));
        assert_eq!(check(&key, t, f, &token, 1_000), None, "expired");
        assert_eq!(check(&key, t, Uuid::now_v7(), &token, 999), None, "another file");
        assert_eq!(check(&key, Uuid::now_v7(), f, &token, 999), None, "another workspace");
        assert_eq!(check(&[8u8; 32], t, f, &token, 999), None, "another key");
        let forged = token.replacen(&u.to_string(), &Uuid::now_v7().to_string(), 1);
        assert_eq!(check(&key, t, f, &forged, 999), None, "another user");
        assert_eq!(check(&key, t, f, "nonsense", 999), None);
        // A session made to look cannot be turned into one that writes by dropping its mark, nor the other way round.
        let looking = sign(&key, 1, t, f, u, 1_000, true);
        assert_eq!(check(&key, t, f, &looking, 999), Some((u, true)));
        assert_eq!(check(&key, t, f, &looking.replacen(".r.", ".", 1), 999), None);
        assert_eq!(check(&key, t, f, &token.replacen(&format!("{u}.1000."), &format!("{u}.1000.r."), 1), 999), None);
        // One that names no version is refused, however it was signed.
        let unversioned = |read_only: bool| URL_SAFE_NO_PAD.encode(keys::mac(&key, &token_message(t, f, u, 1_000, read_only)));
        assert!(parse(&format!("{u}.1000.{}", unversioned(false))).is_none() && parse(&format!("{u}.1000.r.{}", unversioned(true))).is_none());
        assert!(parse(&format!("{u}.1000.v0.{}", URL_SAFE_NO_PAD.encode([0u8; 32]))).is_none(), "no version 0");
        assert_eq!(encode("http://h:1/a b?c=d"), "http%3A%2F%2Fh%3A1%2Fa%20b%3Fc%3Dd");
    }
}
