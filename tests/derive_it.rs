//! What Drive makes of files, proven with the real confined helper (S7-D2, D2b, D3), against a real PostgreSQL
//! (`FERRUM_DRIVE_TEST_DATABASE_URL`, default `.../ferrum_drive_test_gc_drive_derive`, reset first). Its own `main`
//! (`harness = false`): this test program is also the program a helper runs as (`<program> __helper <name>`), as the server is.
//! The operator's sandbox is a pass-through (`/usr/bin/env`); stand-ins serve the renderer and the text recognition service.

use async_trait::async_trait;
use base64::Engine as _;
use ferrum_kernel::files::FileStore;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, SiteRequest, SiteResponse, helper};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// The hooks as the server registers them, and the handle of the stand-in app that calls Drive's operations.
fn registered() -> (HookRegistry, ferrum_kernel::vault::Vault) {
    let mut h = HookRegistry::default();
    ferrum_domain::register(&mut h);
    h.app("drive", &[], ferrum_app_drive::register);
    let mut probe = None;
    h.app("probe", &[], |h| probe = Some(h.vault()));
    h.own("probe", &["probe".to_string()]);
    (h, probe.expect("the probe's handle"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(name) = helper::asked(&args) {
        let mut h = HookRegistry::default();
        h.app("drive", &[], ferrum_app_drive::register);
        helper::serve(&h, name);
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
    println!("derive_it: every check held");
}

#[derive(Default)]
struct MemStore(Mutex<HashMap<String, Vec<u8>>>);

#[async_trait]
impl FileStore for MemStore {
    async fn put(&self, key: &str, data: &[u8]) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().insert(key.to_string(), data.to_vec());
        Ok(())
    }
    async fn get(&self, key: &str) -> ferrum_kernel::Result<Vec<u8>> {
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| Error::NotFound("object".into()))
    }
    async fn delete(&self, key: &str) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

/// A one-answer HTTP stand-in: what reached it (request line and body), and the answer `status` says. `kind` is the body type.
async fn stand_in(seen: Arc<Mutex<Vec<(String, Vec<u8>)>>>, status: Arc<AtomicU16>, reply: &'static str, kind: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let (seen, status) = (seen.clone(), status.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut piece = [0u8; 65536];
                let (head, length) = loop {
                    let n = s.read(&mut piece).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&piece[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let length = head
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        buf.drain(..end + 4);
                        break (head, length);
                    }
                };
                while buf.len() < length {
                    let n = s.read(&mut piece).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&piece[..n]);
                }
                seen.lock().unwrap().push((head.lines().next().unwrap_or_default().to_string(), buf));
                let code = status.load(Ordering::SeqCst);
                let _ = s.write_all(format!("HTTP/1.1 {code} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\r\n{reply}", reply.len()).as_bytes()).await;
            });
        }
    });
    addr
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 90]));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// A one-page PDF, with `text` on it, or none (a scan has no text layer).
fn pdf(text: Option<&str>) -> Vec<u8> {
    use lopdf::content::{Content, Operation};
    use lopdf::{Document, Object, Stream, dictionary};
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let font = doc.add_object(dictionary! {"Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica"});
    let resources = doc.add_object(dictionary! {"Font" => dictionary! {"F1" => font}});
    let ops = match text {
        Some(t) => vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 48.into()]),
            Operation::new("Td", vec![100.into(), 600.into()]),
            Operation::new("Tj", vec![Object::string_literal(t)]),
            Operation::new("ET", vec![]),
        ],
        None => vec![],
    };
    let content = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
    let page = doc.add_object(dictionary! {"Type" => "Page", "Parent" => pages, "Contents" => content});
    doc.objects.insert(
        pages,
        Object::Dictionary(dictionary! {"Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1, "Resources" => resources, "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()]}),
    );
    let catalog = doc.add_object(dictionary! {"Type" => "Catalog", "Pages" => pages});
    doc.trailer.set("Root", catalog);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn docx() -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default();
    z.start_file("[Content_Types].xml", o).unwrap();
    z.write_all(br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).unwrap();
    z.start_file("word/document.xml", o).unwrap();
    z.write_all(br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>budget words</w:t></w:r></w:p></w:body></w:document>"#).unwrap();
    z.finish().unwrap().into_inner()
}

fn mp4() -> Vec<u8> {
    // A box header is enough to be an mp4 by its bytes; no sandbox or no ffmpeg ends before it is read as a video.
    let mut b = vec![0, 0, 0, 24];
    b.extend_from_slice(b"ftypisom\0\0\0\0isomiso2");
    b
}

fn request(tenant: Uuid, user: &Ctx, method: &str, path: &str) -> SiteRequest {
    SiteRequest {
        tenant,
        user: Some(user.clone()),
        method: method.into(),
        path: path.into(),
        query: Map::new(),
        headers: Map::new(),
        body: vec![],
        client_ip: "127.0.0.1".into(),
    }
}

struct U {
    ctx: Ctx,
    space: Uuid,
    root: Uuid,
}

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
    admin: Ctx,
}

impl T {
    async fn user(&self, email: &str, roles: &[&str]) -> U {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let id = self.k.create_user(&self.admin, email, &email.replace("@acme.test", ""), Some("Correct-Horse-9"), &roles, false).await.expect("user");
        let ctx = self.k.load_ctx(self.tenant, id, None, "it".into()).await.expect("ctx");
        let r = self.site(&ctx, "GET", "/space").await.expect("space");
        let s: Value = serde_json::from_slice(&r.body).unwrap();
        U { ctx, space: s["id"].as_str().unwrap().parse().unwrap(), root: s["root_folder"].as_str().unwrap().parse().unwrap() }
    }
    async fn site(&self, ctx: &Ctx, method: &str, path: &str) -> ferrum_kernel::Result<SiteResponse> {
        let site = self.k.hooks.site("drive").expect("drive site").clone();
        let mut r = site.handle(&self.k, request(self.tenant, ctx, method, path)).await?;
        // A stored file the answer names becomes its body, as the server streams it.
        if let Some(i) = r.headers.iter().position(|(k, _)| k == ferrum_kernel::hooks::STREAM_FILE_HEADER) {
            let id: Uuid = r.headers.remove(i).1.parse().expect("a file id");
            r.body = self.k.read_file(&Ctx::system(self.tenant, self.k.registry.schema(self.tenant).await?), id).await?.2;
        }
        Ok(r)
    }
    async fn act(&self, u: &U, action: &str, params: Value) -> ferrum_kernel::Result<Value> {
        self.k.run_action(&u.ctx, "DriveSpace", u.space, action, params).await
    }
    async fn ok(&self, u: &U, action: &str, params: Value) -> Value {
        self.act(u, action, params.clone()).await.unwrap_or_else(|e| panic!("{action} {params}: {e:?}"))
    }
    async fn upload(&self, u: &U, name: &str, data: &[u8]) -> Uuid {
        let v = self.ok(u, "upload", json!({"folder": u.root, "name": name, "content_base64": base64::engine::general_purpose::STANDARD.encode(data)})).await;
        v["id"].as_str().unwrap().parse().unwrap()
    }
    /// The stored file holding a Drive file's current version.
    async fn object(&self, file: Uuid) -> Uuid {
        self.q("select v.stored_file from e_drive_file f join e_drive_file_version v on v.tenant_id = f.tenant_id and v.id = f.current_version where f.tenant_id = $1 and f.id = $2", file)
            .await
            .parse()
            .unwrap()
    }
    async fn q(&self, sql: &str, id: Uuid) -> String {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let v: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).fetch_optional(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        v.unwrap_or_default()
    }
    async fn exec(&self, sql: &str, id: Uuid) {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    async fn count(&self, sql: &str, id: Uuid) -> i64 {
        self.q(&format!("select ({sql})::text"), id).await.parse().unwrap_or(0)
    }
    /// A derivative's state, note and facts, by source and kind.
    async fn derivative(&self, source: Uuid, kind: &str) -> (String, String, Value) {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let row: Option<(String, Option<String>, Value)> = sqlx::query_as(
            "select state, note, facts from drive_derivative where tenant_id = $1 and source = $2 and kind = $3 order by created_at desc limit 1",
        )
        .bind(self.tenant)
        .bind(source)
        .bind(kind)
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        row.map(|(s, n, f)| (s, n.unwrap_or_default(), f)).unwrap_or_default()
    }
}

async fn drain(k: &Kernel) {
    while k.run_jobs_once(8).await.unwrap() > 0 {}
}

async fn boot(url: &str, settings: KernelSettings, store: Arc<MemStore>, fresh: bool) -> (Arc<Kernel>, ferrum_kernel::vault::Vault) {
    let db = Db::connect(DbConfig { url: url.to_string(), max_connections: 20, ..Default::default() }).await.expect("connect");
    if fresh {
        sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;")
            .execute(&db.pool)
            .await
            .expect("reset");
        ferrum_kernel::vault::open(
            &db,
            ferrum_kernel::vault::Opener {
                database_url: url.to_string(),
                file: "/nonexistent/root.key".into(),
                kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
                ..Default::default()
            },
            false,
        )
        .await
        .expect("the vault");
    }
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_drive::packages().expect("app packages"));
    let drive = ferrum_meta::Catalog::from_packages(packages.clone()).expect("catalog");
    let _ = drive;
    // A stand-in app that uses the two operations as another app does (the gate refuses what it does not declare).
    let probe = "package: probe\nversion: 0.0.0\nlabel: Probe (stand-in)\ndepends: [core, drive]\nuses:\n  - {capability: drive.drive_derivative_request.create, version: '^0.4'}\n  - {capability: drive.drive_derivative_request.result, version: '^0.4'}\n";
    packages.extend(ferrum_meta::catalog::load_embedded(&[("probe", "package.yaml", probe)]).expect("probe stand-in"));
    let catalog = ferrum_meta::Catalog::from_packages(packages).expect("catalog");
    let (hooks, probe) = registered();
    let k = Kernel::boot(db, catalog, hooks, settings, None).await.expect("boot");
    k.set_file_store(store);
    (k, probe)
}

async fn scenario() {
    let url =
        std::env::var("FERRUM_DRIVE_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_drive_test_gc_drive_derive".into());
    let store = Arc::new(MemStore::default());
    let converted = Arc::new(Mutex::new(Vec::new()));
    let (renderer_status, ocr_status) = (Arc::new(AtomicU16::new(200)), Arc::new(AtomicU16::new(200)));
    let renderer = stand_in(converted.clone(), renderer_status, "%PDF-1.7 converted", "application/pdf").await;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let ocr = stand_in(asked.clone(), ocr_status.clone(), "invoice ninety", "text/plain").await;
    // A pass-through in place of the operator's sandbox: what the platform enforces by itself is what is tested here.
    let sandbox = Some(vec!["/usr/bin/env".to_string()]);
    let (k, probe) = boot(
        &url,
        KernelSettings { pdf_url: Some(renderer), helper_sandbox: sandbox.clone(), public_url: Some("https://erp.acme.test".into()), ..Default::default() },
        store.clone(),
        true,
    )
    .await;
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["drive".into(), "probe".into()],
            settings: None,
        })
        .await
        .expect("tenant");
    let session = k.login("acme", "admin@acme.test", "Correct-Horse-9").await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let t = T { k: k.clone(), tenant, admin: admin.clone() };
    let alice = t.user("alice@acme.test", &["Drive User"]).await;
    let bob = t.user("bob@acme.test", &["Drive User"]).await;
    let system = Ctx::system(tenant, k.registry.schema(tenant).await.unwrap());
    let ask = |source: Uuid, kind: &str| {
        let (k, ctx, kind) = (k.clone(), alice.ctx.clone(), kind.to_string());
        async move {
            k.insert(&ctx, "DriveDerivativeRequest", [("source".to_string(), json!(source)), ("kind".to_string(), json!(kind))].into_iter().collect::<Doc>())
                .await
        }
    };

    // 1. thumbnail_of_a_png
    {
        let file = t.upload(&alice, "photo.png", &png(640, 480)).await;
        drain(&k).await;
        let (state, _, facts) = t.derivative(t.object(file).await, "thumbnail").await;
        assert_eq!(state, "done", "thumbnail_of_a_png");
        // The facts describe the source (as the makers on main and a poster's do); the thumbnail itself is 320 x 240.
        assert_eq!((facts["width"].as_i64(), facts["height"].as_i64()), (Some(640), Some(480)), "thumbnail_of_a_png: {facts}");
        let got = t.site(&alice.ctx, "GET", &format!("/files/{file}/thumbnail")).await.expect("thumbnail_of_a_png");
        assert_eq!(got.status, 200);
        let thumb = image::load_from_memory(&got.body).expect("a picture");
        assert_eq!((thumb.width(), thumb.height()), (320, 240), "thumbnail_of_a_png");
        let listed = t.ok(&alice, "list_folder", json!({"folder": alice.root})).await;
        assert!(
            listed["items"].as_array().unwrap().iter().any(|i| i["id"] == json!(file) && i["thumbnail"] == json!(true)),
            "thumbnail_of_a_png: the list says it has one"
        );
    }
    // 2. pdf_words_are_searchable_and_scanned_is_said
    {
        let file = t.upload(&alice, "harvest.pdf", &pdf(Some("the quarterly harvest report for the northern orchards"))).await;
        let scan = t.upload(&alice, "scan.pdf", &pdf(None)).await;
        drain(&k).await;
        let (state, _, facts) = t.derivative(t.object(file).await, "text").await;
        assert_eq!((state.as_str(), facts["pages"].as_i64(), facts["scanned"].as_bool()), ("done", Some(1), Some(false)), "pdf_words: {facts}");
        let found = t.ok(&alice, "search", json!({"query": "harvest"})).await;
        let hit = found["items"].as_array().unwrap().iter().find(|i| i["id"] == json!(file)).expect("pdf_words: found").clone();
        assert!(hit["snippet"].as_str().unwrap_or_default().contains("harvest"), "{hit}");
        assert_eq!(t.derivative(t.object(scan).await, "text").await.2["scanned"], json!(true), "a PDF with no text layer is a scan");
    }
    // 3. office_to_pdf_through_the_renderer: first a server with no renderer, then the one that has it
    {
        let (none, _) = boot(&url, KernelSettings { helper_sandbox: sandbox.clone(), ..Default::default() }, store.clone(), false).await;
        let file = t.upload(&alice, "budget.docx", &docx()).await;
        let object = t.object(file).await;
        let req = ask(object, "pdf").await.expect("an app or a person asks for a PDF");
        let _ = req;
        drain(&none).await;
        let (state, note, _) = t.derivative(object, "pdf").await;
        assert_eq!(state, "skipped", "office_to_pdf: no renderer");
        assert!(note.contains("converter is not set up"), "{note}");
        t.exec("update drive_derivative set done_at = now() - interval '2 hours' where tenant_id = $1 and source = $2 and kind = 'pdf'", object).await;
        ferrum_app_drive::maintenance(&k, tenant).await.expect("upkeep");
        drain(&k).await;
        assert_eq!(t.derivative(object, "pdf").await.0, "done", "office_to_pdf: made when the renderer is there");
        assert_eq!(converted.lock().unwrap().iter().filter(|(line, _)| line.contains("/forms/libreoffice/convert")).count(), 1, "one POST to the renderer");
    }
    // 4. without_a_sandbox_nothing_is_parsed_and_it_says_so
    {
        let (bare, _) = boot(&url, KernelSettings::default(), store.clone(), false).await;
        let file = t.upload(&alice, "bare.pdf", &pdf(Some("nothing parsed"))).await;
        let object = t.object(file).await;
        let req = ask(object, "text").await.expect("a request");
        drain(&bare).await;
        let (state, note, _) = t.derivative(object, "text").await;
        assert_eq!(state, "skipped");
        assert!(note.contains("file helpers are not configured on this installation"), "{note}");
        let id: Uuid = req["id"].as_str().unwrap().parse().unwrap();
        let result = k.run_action(&alice.ctx, "DriveDerivativeRequest", id, "result", json!({})).await.expect("result");
        assert_eq!((result["state"].as_str(), result["text"].is_null()), (Some("Skipped"), true), "{result}");
        // 11a. video_without_a_sandbox_is_skipped
        let video = t.upload(&alice, "clip.mp4", &mp4()).await;
        let vobject = t.object(video).await;
        for kind in ["poster"] {
            let _ = ask(vobject, kind).await;
        }
        drain(&bare).await;
        assert!(t.derivative(vobject, "poster").await.1.contains("file helpers are not configured on this installation"), "video_without_a_sandbox_is_skipped");
    }
    // 5. capability_create_and_result_through_the_gate (the request answers once, the event is written once)
    let words_file = t.upload(&alice, "gate.txt", b"gate words about zebras").await;
    let words_object = t.object(words_file).await;
    {
        let create = |key: &str| {
            let (k, system, key, probe) = (k.clone(), system.clone(), key.to_string(), &probe);
            async move {
                let mut tx = k.db.tenant_tx(tenant).await.unwrap();
                let inv = ferrum_kernel::capability::Invocation::new(
                    "drive.drive_derivative_request.create",
                    json!({"values": {"source": words_object, "kind": "text"}}),
                )
                .key(&key);
                let out = k.call_tx(probe, &system, &mut tx, &inv).await.map(|r| r.result);
                tx.commit().await.unwrap();
                out
            }
        };
        let first = create("probe:text:gate").await.expect("gate create");
        assert_eq!(first["state"], json!("Queued"), "{first}");
        drain(&k).await;
        let id: Uuid = first["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(
            t.count("select count(*) from outbox where tenant_id = $1 and topic = 'drive.derivative_ready' and record_id = $2", id).await,
            1,
            "exactly one event"
        );
        let result = k.run_action(&system, "DriveDerivativeRequest", id, "result", json!({})).await.expect("result");
        assert!(result["text"].as_str().unwrap_or_default().contains("zebras"), "{result}");
        let again = create("probe:text:gate").await.expect("the same key");
        assert_eq!(again["id"], first["id"], "the same key answers the same record");
        assert_eq!(
            t.count("select count(*) from outbox where tenant_id = $1 and topic = 'drive.derivative_ready' and record_id = $2", id).await,
            1,
            "no second event"
        );
    }
    // 6. an_apps_result_for_another_record_is_a_copy_tied_to_it
    {
        let picture = t.upload(&alice, "tie.png", &png(640, 480)).await;
        let object = t.object(picture).await;
        let other = t.upload(&alice, "other.txt", b"another record").await;
        drain(&k).await;
        let own = t.derivative(object, "thumbnail").await;
        assert_eq!(own.0, "done");
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let made = k
            .insert_tx(
                &system,
                &mut tx,
                "DriveDerivativeRequest",
                [("source", json!(object)), ("kind", json!("thumbnail")), ("for_entity", json!("DriveFile")), ("for_record", json!(other))]
                    .into_iter()
                    .map(|(a, b)| (a.to_string(), b))
                    .collect(),
            )
            .await
            .expect("an app asks for another record");
        tx.commit().await.unwrap();
        drain(&k).await;
        let id = made["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let result = k.run_action(&system, "DriveDerivativeRequest", id, "result", json!({})).await.expect("result");
        let copy: Uuid = result["file"].as_str().expect("a copy").parse().unwrap();
        let tied = t.q("select entity || ':' || record_id::text from file_object where tenant_id = $1 and id = $2", copy).await;
        assert_eq!(tied, format!("DriveFile:{other}"), "the copy is tied to the other record");
    }
    // 7. a_person_cannot_ask_for_a_file_they_cannot_download
    {
        let private = t.upload(&alice, "private.txt", b"mine alone").await;
        let object = t.object(private).await;
        let rows = t.count("select count(*) from e_drive_derivative_request where tenant_id = $1 and $2::uuid is not null", object).await;
        let e = k
            .insert(
                &bob.ctx,
                "DriveDerivativeRequest",
                [("source".to_string(), json!(object)), ("kind".to_string(), json!("text"))].into_iter().collect::<Doc>(),
            )
            .await
            .expect_err("not Bob's");
        assert!(matches!(e, Error::NotFound(_)), "a_person_cannot_ask: {e:?}");
        assert_eq!(t.count("select count(*) from e_drive_derivative_request where tenant_id = $1 and $2::uuid is not null", object).await, rows, "no row");
    }
    // 8. two_equal_asks_make_one_result
    {
        let file = t.upload(&alice, "twice.txt", b"made once").await;
        let object = t.object(file).await;
        let (a, b) = tokio::join!(ask(object, "text"), ask(object, "text"));
        let (a, b) = (a.expect("first"), b.expect("second"));
        drain(&k).await;
        assert_eq!(t.count("select count(*) from drive_derivative where tenant_id = $1 and source = $2 and kind = 'text'", object).await, 1, "one result");
        let key = t.q("select id::text from drive_derivative where tenant_id = $1 and source = $2 and kind = 'text'", object).await;
        assert_eq!(
            t.count(
                &format!("select count(*) from job where tenant_id = $1 and kind = 'drive.derive' and dedupe_key = '{key}' and $2::uuid is not null"),
                object
            )
            .await,
            1,
            "one job"
        );
        for r in [a, b] {
            let id: Uuid = r["id"].as_str().unwrap().parse().unwrap();
            assert_eq!(
                t.count("select count(*) from outbox where tenant_id = $1 and topic = 'drive.derivative_ready' and record_id = $2", id).await,
                1,
                "one event each"
            );
        }
    }
    // 9. rerun_is_refused_while_running
    {
        let file = t.upload(&alice, "rerun.txt", b"again").await;
        let object = t.object(file).await;
        let req = ask(object, "text").await.expect("a request");
        drain(&k).await;
        let d: Uuid = t.q("select id::text from drive_derivative where tenant_id = $1 and source = $2 and kind = 'text'", object).await.parse().unwrap();
        t.exec("update drive_derivative set state = 'running' where tenant_id = $1 and id = $2", d).await;
        let id: Uuid = req["id"].as_str().unwrap().parse().unwrap();
        let e = k.run_action(&admin, "DriveDerivativeRequest", id, "rerun", json!({})).await.expect_err("while running");
        assert!(matches!(&e, Error::Conflict(m) if m == "it is being made now: ask again when it is done"), "{e:?}");
    }
    // 10. a_source_that_went_keeps_nothing
    {
        let file = t.upload(&alice, "gone.png", &png(200, 200)).await;
        let object = t.object(file).await;
        t.exec("update drive_derivative set state = 'running' where tenant_id = $1 and source = $2 and kind = 'thumbnail'", object).await;
        t.ok(&alice, "trash", json!({"item": file})).await;
        t.ok(&alice, "delete_forever", json!({"item": file})).await;
        drain(&k).await;
        assert_eq!(t.count("select count(*) from drive_derivative where tenant_id = $1 and source = $2", object).await, 0, "no row");
        assert_eq!(
            t.count(
                "select count(*) from file_object where tenant_id = $1 and file_name like '%.thumbnail.%' and entity = 'DriveFile' and record_id = $2",
                file
            )
            .await,
            0,
            "no orphan"
        );
    }
    // 11b. video_without_ffmpeg_is_skipped
    {
        ferrum_kernel::env::set([("FERRUM_DRIVE_FFMPEG".to_string(), None)].into_iter().collect());
        let video = t.upload(&alice, "clip2.mp4", &mp4()).await;
        let object = t.object(video).await;
        let _ = ask(object, "poster").await;
        drain(&k).await;
        assert!(t.derivative(object, "poster").await.1.contains("video processing is not set up"), "video_without_ffmpeg_is_skipped");
    }
    // 12. poster_of_a_short_mp4: only with a real ffmpeg
    match std::env::var("FERRUM_TEST_FFMPEG") {
        Ok(path) if !path.is_empty() => {
            ferrum_kernel::env::set([("FERRUM_DRIVE_FFMPEG".to_string(), Some(path))].into_iter().collect());
            // The clip comes from the file named by FERRUM_TEST_VIDEO (a few seconds of an mp4).
            let clip = std::fs::read(std::env::var("FERRUM_TEST_VIDEO").expect("FERRUM_TEST_VIDEO names a short mp4")).unwrap();
            let video = t.upload(&alice, "real.mp4", &clip).await;
            let object = t.object(video).await;
            let _ = ask(object, "poster").await;
            drain(&k).await;
            assert_eq!(t.derivative(object, "poster").await.0, "done", "poster_of_a_short_mp4");
        }
        _ => println!("skipped: no ffmpeg (poster_of_a_short_mp4)"),
    }
    // 13. ocr_5xx_retries_4xx_fails_and_a_sandbox_never_calls
    {
        ferrum_kernel::env::set([("FERRUM_DRIVE_OCR_URL".to_string(), Some(ocr.clone()))].into_iter().collect());
        let scan = t.upload(&alice, "scan2.pdf", &pdf(None)).await;
        let object = t.object(scan).await;
        ocr_status.store(503, Ordering::SeqCst);
        drain(&k).await;
        let ocr_state = t.derivative(object, "ocr").await.0;
        assert!(matches!(ocr_state.as_str(), "queued" | "running"), "a 503 is tried again: {ocr_state}");
        ocr_status.store(422, Ordering::SeqCst);
        t.exec("update drive_derivative set state = 'queued', attempts = 0 where tenant_id = $1 and source = $2 and kind = 'ocr'", object).await;
        t.exec("update job set run_at = now() where tenant_id = $1 and kind = 'drive.derive' and $2::uuid is not null and status = 'queued'", object).await;
        drain(&k).await;
        assert_eq!(t.derivative(object, "ocr").await.0, "failed", "a 422 is final");
        // A sandbox workspace (a copy under another id, marked as the platform marks it) never calls it.
        let before = asked.lock().unwrap().len();
        let copy = k
            .create_tenant(NewTenant {
                slug: "acme-try".into(),
                name: "Acme (sandbox)".into(),
                admin_email: "admin@acme.test".into(),
                admin_password: "Correct-Horse-9".into(),
                admin_name: None,
                packages: vec!["drive".into()],
                settings: None,
            })
            .await
            .expect("a workspace for the copy");
        let mut tx = k.db.system_tx().await.unwrap();
        for sql in [
            "alter table tenant disable trigger tenant_sandbox_kept",
            "update tenant set sandbox_of = $1, sandbox_from = 'here', sandbox_until = current_date + 30 where id = $2",
            "alter table tenant enable trigger tenant_sandbox_kept",
        ] {
            sqlx::query(sql).bind(tenant).bind(copy).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
        let session = k.login("acme-try", "admin@acme.test", "Correct-Horse-9").await.expect("login");
        let admin2 = k.load_ctx(copy, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
        let t2 = T { k: k.clone(), tenant: copy, admin: admin2 };
        let carol = t2.user("carol@acme.test", &["Drive User"]).await;
        let scan = t2.upload(&carol, "sandbox-scan.pdf", &pdf(None)).await;
        drain(&k).await;
        assert_eq!(t2.derivative(t2.object(scan).await, "ocr").await.0, "skipped", "refused in a sandbox");
        assert_eq!(asked.lock().unwrap().len(), before, "the stand-in saw no request");
    }
    // 14. scanned_pdf_goes_to_ocr_and_its_words_are_searchable
    {
        ferrum_kernel::env::set([("FERRUM_DRIVE_OCR_URL".to_string(), Some(ocr.clone()))].into_iter().collect());
        ocr_status.store(200, Ordering::SeqCst);
        let scan = t.upload(&alice, "scan3.pdf", &pdf(None)).await;
        drain(&k).await;
        drain(&k).await;
        let found = t.ok(&alice, "search", json!({"query": "ninety"})).await;
        assert!(found["items"].as_array().unwrap().iter().any(|i| i["id"] == json!(scan)), "the recognised words are found");
    }
    println!("derive_it: cases 1 to 14 held");
    pictures(&t, &k, &alice, &bob, &admin).await;
}

/// D2b: presets, focal point, pictures by address (cases 15 to 21).
async fn pictures(t: &T, k: &Arc<Kernel>, alice: &U, bob: &U, admin: &Ctx) {
    let get = |u: &U, path: String| {
        let (t, ctx) = (t, u.ctx.clone());
        async move { t.site(&ctx, "GET", &path).await }
    };
    // 15. preset_snaps_and_resolves
    let picture = t.upload(alice, "wide.png", &png(1600, 1000)).await;
    {
        let made = k
            .insert(
                admin,
                "DriveImagePreset",
                [("preset_name", json!("card")), ("width", json!(300)), ("height", json!(190)), ("fit", json!("cover"))]
                    .into_iter()
                    .map(|(a, b)| (a.to_string(), b))
                    .collect(),
            )
            .await
            .expect("a preset");
        assert_eq!((made["width"].as_i64(), made["height"].as_i64()), (Some(320), Some(192)), "preset_snaps: {made:?}");
        let bad = k
            .insert(admin, "DriveImagePreset", [("preset_name", json!("Card")), ("width", json!(300))].into_iter().map(|(a, b)| (a.to_string(), b)).collect())
            .await
            .expect_err("a capital letter");
        assert!(bad.to_string().contains("preset_name"), "{bad:?}");
        let served = get(alice, format!("/files/{picture}/image/card")).await.expect("image/card");
        assert_eq!(served.status, 200);
        let img = image::load_from_memory(&served.body).expect("a picture");
        assert_eq!((img.width(), img.height()), (320, 192), "preset_snaps_and_resolves");
    }
    // 16. on_request_variant_is_made_once_and_served
    {
        // Not the preset's own spec (320 x 192 cover JPEG is "card", made already and kept as the workspace's).
        for _ in 0..2 {
            assert_eq!(get(alice, format!("/files/{picture}/image/w256-h192-cover-jpeg")).await.expect("variant").status, 200);
        }
        let object = t.object(picture).await;
        assert_eq!(t.count("select count(*) from drive_derivative where tenant_id = $1 and source = $2 and kind = 'image' and on_request and spec->>'width' = '256' and spec->>'format' = 'jpeg'", object).await, 1, "made once");
    }
    // 17. on_request_specs_off_the_list_are_refused
    {
        assert!(get(alice, format!("/files/{picture}/image/w333-h192-cover-jpeg")).await.is_err(), "a size off the list");
        assert!(get(alice, format!("/files/{picture}/image/w320-h192-cover-jpeg-crop")).await.is_err(), "no crop in an address");
    }
    // 18. twenty_on_request_variants_per_version_then_429
    {
        let fresh = t.upload(alice, "many.png", &png(1600, 1000)).await;
        let sizes = [64, 128, 192, 256, 320, 480, 640, 800, 1024, 1280];
        let mut made = 0;
        'all: for w in sizes {
            for fmt in ["jpeg", "png"] {
                if made == 20 {
                    break 'all;
                }
                let r = get(alice, format!("/files/{fresh}/image/w{w}-contain-{fmt}")).await.expect("one of twenty");
                assert!(r.status == 200 || r.status == 202);
                made += 1;
            }
        }
        let e = get(alice, format!("/files/{fresh}/image/w1600-contain-jpeg")).await.expect_err("the 21st");
        assert!(matches!(e, Error::TooManyRequests(_)) && e.to_string().contains("use a preset"), "twenty_on_request: {e:?}");
    }
    // 19. unused_on_request_variants_are_evicted
    {
        let object = t.object(picture).await;
        t.exec("update drive_derivative set last_used_at = now() - interval '31 days' where tenant_id = $1 and source = $2 and on_request", object).await;
        ferrum_app_drive::maintenance(k, t.tenant).await.expect("upkeep");
        assert_eq!(t.count("select count(*) from drive_derivative where tenant_id = $1 and source = $2 and on_request", object).await, 0, "evicted");
        assert!(
            t.count("select count(*) from drive_derivative where tenant_id = $1 and source = $2 and kind = 'image'", object).await >= 1,
            "a preset's result stays"
        );
    }
    // 20. focal_point_needs_edit_and_an_image
    {
        t.ok(alice, "share", json!({"item": picture, "email": "bob@acme.test", "permission": "View"})).await;
        let e = t.act(bob, "set_focal_point", json!({"file": picture, "x": 0.5, "y": 0.5})).await.expect_err("View");
        assert!(matches!(e, Error::Forbidden(_)), "{e:?}");
        let pdf_file = t.upload(alice, "not-a-picture.pdf", &pdf(Some("x"))).await;
        let e = t.act(alice, "set_focal_point", json!({"file": pdf_file, "x": 0.5, "y": 0.5})).await.expect_err("a PDF");
        assert!(e.to_string().contains("pictures"), "{e:?}");
        let before = get(alice, format!("/files/{picture}/image/w320-h192-cover-jpeg")).await.expect("before");
        let digest = |o: Uuid| {
            t.q("select spec_digest from drive_derivative where tenant_id = $1 and source = $2 and kind = 'image' and on_request order by created_at desc limit 1", o)
        };
        let object = t.object(picture).await;
        let first = digest(object).await;
        let _ = before;
        t.ok(alice, "set_focal_point", json!({"file": picture, "x": 0.9, "y": 0.1})).await;
        let _ = get(alice, format!("/files/{picture}/image/w320-h192-cover-jpeg")).await.expect("after");
        assert_ne!(digest(object).await, first, "a cover made after has another digest");
        let cleared = t.ok(alice, "set_focal_point", json!({"file": picture})).await;
        assert!(cleared["focal_x"].is_null() && cleared["focal_y"].is_null(), "{cleared}");
    }
    // 21. a_viewer_without_access_gets_404_on_thumbnail_preview_and_image
    {
        let secret = t.upload(alice, "secret.png", &png(300, 300)).await;
        for path in [format!("/files/{secret}/thumbnail"), format!("/files/{secret}/preview"), format!("/files/{secret}/image/w320-contain-jpeg")] {
            let e = get(bob, path.clone()).await.expect_err("not Bob's");
            assert!(matches!(e, Error::NotFound(_)), "{path}: {e:?}");
        }
    }
}
