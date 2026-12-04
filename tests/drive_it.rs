//! End-to-end Drive test against a real PostgreSQL (`FERRUM_DRIVE_TEST_DATABASE_URL`, default
//! `postgres://ferrum:ferrum@localhost:5432/ferrum_drive_test`). The database is reset first.
//!
//! A company's people use Drive the way the web app and AI agents do — through actions on their
//! own Drive Space, the signed-in Site endpoints and public links: uploads with sniffed types and
//! name clashes, folders, sharing with people and roles (inheritance, upgrades, revocation, role
//! removal, expiry), team folders with members and quotas, versions, check-out, restore, moves
//! (cycles refused, also under concurrency), copies, trash, restore and purge, public links
//! (passwords, lockout, expiry, download caps under concurrency), quotas under concurrent
//! uploads, reports — and every way a file could leak (generic records API, search, files API,
//! collaboration, audit, reports, listings, breadcrumbs, activity, shares, links) is probed for
//! someone who may not see it. Usage counters, tree paths and stored objects are checked for
//! consistency at the end.

use async_trait::async_trait;
use base64::Engine as _;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery, SiteRequest, SiteResponse};
use ferrum_meta::Catalog;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn uid(v: &Value) -> Uuid {
    v["id"].as_str().unwrap_or_else(|| panic!("no id in {v}")).parse().unwrap()
}

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// `len` bytes that are a PNG as far as anyone sniffing can tell.
fn png(len: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.resize(len, 7);
    v
}

fn names(list: &Value) -> Vec<String> {
    list.as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap().to_string()).collect()
}

fn code(e: &Error) -> &'static str {
    e.code()
}

/// The platform's object storage, in memory.
#[derive(Default)]
struct MemStore(Mutex<HashMap<String, Vec<u8>>>);

#[async_trait]
impl ferrum_kernel::files::FileStore for MemStore {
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

/// A person using Drive.
#[derive(Clone)]
struct U {
    id: Uuid,
    email: String,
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
    async fn person(&self, email: &str, roles: &[&str]) -> (Uuid, Ctx) {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let id = self.k.create_user(&self.admin, email, &email.replace("@acme.test", ""), Some("Correct-Horse-9"), &roles, false).await.expect("user");
        (id, self.k.load_ctx(self.tenant, id, None, "it".into()).await.expect("ctx"))
    }

    /// A Drive user whose space is opened through the Site (`GET /space`).
    async fn user(&self, email: &str, roles: &[&str]) -> U {
        let (id, ctx) = self.person(email, roles).await;
        let s = self.json(self.site(Some(&ctx), "GET", "/space", &[], &[], vec![]).await.expect("space"));
        U { id, email: email.into(), ctx, space: uid(&s), root: s["root_folder"].as_str().unwrap().parse().unwrap() }
    }

    async fn refresh(&self, u: &mut U) {
        self.k.invalidate_user(self.tenant, u.id);
        u.ctx = self.k.load_ctx(self.tenant, u.id, None, "it".into()).await.expect("ctx");
    }

    async fn act(&self, u: &U, action: &str, params: Value) -> ferrum_kernel::Result<Value> {
        self.k.run_action(&u.ctx, "DriveSpace", u.space, action, params).await
    }
    async fn ok(&self, u: &U, action: &str, params: Value) -> Value {
        self.act(u, action, params.clone()).await.unwrap_or_else(|e| panic!("{} {action} {params}: {e:?}", u.email))
    }
    async fn no(&self, u: &U, action: &str, params: Value) -> Error {
        match self.act(u, action, params.clone()).await {
            Ok(v) => panic!("{} {action} {params} should have been refused, got {v}", u.email),
            Err(e) => e,
        }
    }
    /// Refused exactly like an item that does not exist.
    async fn hidden(&self, u: &U, action: &str, params: Value) {
        let e = self.no(u, action, params.clone()).await;
        assert_eq!(e.to_string(), "Drive item not found", "{} {action} {params}: {e:?}", u.email);
    }

    /// A request to Drive's site, answered as the server sends it: a stored file the answer names
    /// (`SiteResponse::file`) becomes its body, as the server streams it from storage.
    async fn site(
        &self,
        user: Option<&Ctx>,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> ferrum_kernel::Result<SiteResponse> {
        let mut r = self.site_raw(user, method, path, query, headers, body).await?;
        if let Some(i) = r.headers.iter().position(|(k, _)| k == ferrum_kernel::hooks::STREAM_FILE_HEADER) {
            let id: Uuid = r.headers.remove(i).1.parse().expect("a file id");
            r.body = self.k.read_file(&Ctx::system(self.tenant, self.k.registry.schema(self.tenant).await?), id).await?.2;
        }
        Ok(r)
    }

    /// Drive's own answer, before the server streams a file it names.
    async fn site_raw(
        &self,
        user: Option<&Ctx>,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> ferrum_kernel::Result<SiteResponse> {
        let site = self.k.hooks.site("drive").expect("drive site").clone();
        site.handle(&self.k, request(self.tenant, user, method, path, query, headers, body)).await
    }
    fn json(&self, r: SiteResponse) -> Value {
        serde_json::from_slice(&r.body).unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&r.body)))
    }

    async fn upload(&self, u: &U, folder: Uuid, name: &str, data: &[u8]) -> Value {
        self.ok(u, "upload", json!({"folder": folder, "name": name, "content_base64": b64(data)})).await
    }
    async fn folder(&self, u: &U, parent: Uuid, name: &str) -> Uuid {
        uid(&self.ok(u, "create_folder", json!({"parent": parent, "name": name})).await)
    }

    async fn scalar(&self, sql: &str, id: Option<Uuid>) -> i64 {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let v: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        v
    }
    async fn exec(&self, sql: &str, id: Uuid) {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    async fn exec_with(&self, sql: &str, id: Uuid, data: &[u8]) {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).bind(data).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    async fn used(&self, space_or_team: Uuid) -> i64 {
        self.scalar(
            "select coalesce((select used_bytes from e_drive_space where tenant_id = $1 and id = $2), \
             (select used_bytes from e_drive_folder where tenant_id = $1 and id = $2), -1)",
            Some(space_or_team),
        )
        .await
    }

    /// Usage counters equal the bytes of every version in each tree; every stored object belongs
    /// to exactly one version and nothing is left unattached; every item's place in the tree
    /// agrees with its parent's.
    async fn consistent(&self) {
        let off = self
            .scalar(
                "with kept as (select v.tenant_id, v.file, v.size from e_drive_file_version v union all select i.tenant_id, i.file, i.size from drive_doc_image i) \
                 select count(*) from (select coalesce(s.used_bytes, 0) as used, coalesce((select sum(v.size) from kept v \
                 join e_drive_file f on f.tenant_id = v.tenant_id and f.id = v.file where v.tenant_id = s.tenant_id and f.root = s.root_folder), 0) as stored \
                 from e_drive_space s where s.tenant_id = $1 and $2::uuid is null union all \
                 select coalesce(t.used_bytes, 0), coalesce((select sum(v.size) from kept v join e_drive_file f on f.tenant_id = v.tenant_id \
                 and f.id = v.file where v.tenant_id = t.tenant_id and f.root = t.id), 0) from e_drive_folder t where t.tenant_id = $1 and t.is_team) x \
                 where used <> stored",
                None,
            )
            .await;
        assert_eq!(off, 0, "usage counters match stored versions and documents' images");
        let orphans = self
            .scalar(
                "select count(*) from file_object fo where fo.tenant_id = $1 and $2::uuid is null and (fo.entity is null or (fo.entity = 'DriveFile' \
                 and not exists (select 1 from e_drive_file_version v where v.tenant_id = fo.tenant_id and v.stored_file = fo.id::text) \
                 and not exists (select 1 from drive_doc_image i where i.tenant_id = fo.tenant_id and i.object = fo.id and i.file = fo.record_id) \
                 and not exists (select 1 from drive_derivative d where d.tenant_id = fo.tenant_id and d.result_file = fo.id)))",
                None,
            )
            .await;
        assert_eq!(orphans, 0, "no stored object without a version, none unattached");
        let missing = self
            .scalar(
                "select count(*) from e_drive_file_version v where v.tenant_id = $1 and $2::uuid is null and not exists \
                 (select 1 from file_object fo where fo.tenant_id = v.tenant_id and fo.id::text = v.stored_file and fo.entity = 'DriveFile' and fo.record_id = v.file)",
                None,
            )
            .await;
        assert_eq!(missing, 0, "every version's object exists and is attached to its file");
        let lost = self
            .scalar(
                "select count(*) from drive_doc_image i where i.tenant_id = $1 and $2::uuid is null and not exists \
                 (select 1 from file_object fo where fo.tenant_id = i.tenant_id and fo.id = i.object and fo.entity = 'DriveFile' and fo.record_id = i.file)",
                None,
            )
            .await;
        assert_eq!(lost, 0, "every document image's object exists and is attached to its document");
        let misplaced = self
            .scalar(
                "select count(*) from (select c.id from e_drive_folder c join e_drive_folder p on p.tenant_id = c.tenant_id and p.id = c.parent \
                   where c.tenant_id = $1 and (c.ancestors <> p.ancestors || jsonb_build_array(p.id::text) or c.root is distinct from coalesce(p.root, p.id) \
                   or c.owner is distinct from p.owner) \
                 union all select c.id from e_drive_file c join e_drive_folder p on p.tenant_id = c.tenant_id and p.id = c.folder \
                   where c.tenant_id = $1 and (c.ancestors <> p.ancestors || jsonb_build_array(p.id::text) or c.root is distinct from coalesce(p.root, p.id) \
                   or c.owner is distinct from p.owner)) x where $2::uuid is null",
                None,
            )
            .await;
        assert_eq!(misplaced, 0, "every item's enclosing folders, top folder and owner follow its parent");
    }
}

fn request(tenant: Uuid, user: Option<&Ctx>, method: &str, path: &str, query: &[(&str, &str)], headers: &[(&str, &str)], body: Vec<u8>) -> SiteRequest {
    SiteRequest {
        tenant,
        user: user.cloned(),
        method: method.into(),
        path: path.into(),
        query: query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<Map<String, Value>>(),
        headers: headers.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<Map<String, Value>>(),
        body,
        client_ip: "127.0.0.1".into(),
    }
}

/// The platform's packages, Drive's, and the Mail app's `Communication` as far as Drive writes it.
fn drive_catalog() -> Catalog {
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_drive::packages().expect("app packages"));
    // The Mail app's `Communication`, as far as Drive writes it (delivery is Mail's job).
    packages.extend(
        ferrum_meta::catalog::load_embedded(&[
            // With a role of its own, for people who hold another app's role (sharing with roles).
            (
                "comms",
                "package.yaml",
                "package: comms\nversion: 0.0.0\nlabel: Mail (stand-in)\ndepends: [core]\nroles:\n  - name: Comms User\n    description: Another app's role\n    permissions: []\n",
            ),
            (
                "comms",
                "entities/mail.yaml",
                "- name: Communication\n  label: Communication\n  kind: master\n  title_field: subject\n  fields:\n\
                 \x20   - {name: subject, type: data, max_length: 998}\n\
                 \x20   - {name: channel, type: select, options: [Email, SMS, Chat, Phone, Note, Meeting], default: Email, required: true}\n\
                 \x20   - {name: direction, type: select, options: [Sent, Received], default: Sent, required: true}\n\
                 \x20   - {name: recipients, type: text}\n    - {name: content, type: text}\n    - {name: text_content, type: text}\n",
            ),
        ])
        .expect("mail stand-in"),
    );
    // Another app (a stand-in) that uses every action of a Drive Space through the gate, as Docs uses some, and what
    // other apps are told of a file.
    let mut uses: String = space_actions().iter().map(|(a, _)| format!("  - {{capability: drive.drive_space.{a}, version: '>=0.3.1, <0.5'}}\n")).collect();
    for capability in ["drive.drive_file.facts", "drive.drive_space.list"] {
        uses.push_str(&format!("  - {{capability: {capability}, version: '>=0.3.2, <0.5'}}\n"));
    }
    let probe = format!("package: probe\nversion: 0.0.0\nlabel: Probe (stand-in)\ndepends: [core, drive]\nuses:\n{uses}");
    packages.extend(ferrum_meta::catalog::load_embedded(&[("probe", "package.yaml", &probe)]).expect("probe stand-in"));
    Catalog::from_packages(packages).expect("catalog")
}

/// Every action of a Drive Space, with the parameters it declares (the gate lets no other through).
fn space_actions() -> Vec<(String, Vec<String>)> {
    let drive = ferrum_app_drive::packages().expect("app packages").into_iter().find(|p| p.name() == "drive").expect("the drive package");
    let space = drive.entities.iter().find(|e| e.name == "DriveSpace").expect("DriveSpace");
    space.actions.iter().map(|a| (a.name.clone(), a.params.iter().map(|p| p.name.clone()).collect())).collect()
}

/// What opens the test's vault: the database password of `url`, with Argon2id kept cheap for tests.
fn opener(url: &str) -> ferrum_kernel::vault::Opener {
    ferrum_kernel::vault::Opener {
        database_url: url.to_string(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    }
}

fn header<'a>(r: &'a SiteResponse, name: &str) -> Option<&'a str> {
    r.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

#[test]
fn drive_end_to_end() {
    // Unoptimized async hook chains under one long scenario need far more than 2 MiB (16 overflowed on 4 Dec).
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(64 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let db_url = std::env::var("FERRUM_DRIVE_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_drive_test".into());
    let db = Db::connect(DbConfig { url: db_url.clone(), max_connections: 40, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    // The vault, opened as a server opens it (its credential slot, from the address's password), once migrated.
    ferrum_kernel::vault::open(&db, opener(&db_url), false).await.expect("the vault");
    let catalog = drive_catalog();
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    // As the server registers it, with its own vault handle.
    hooks.app("drive", &[], ferrum_app_drive::register);
    // The stand-in app calling Drive, with the handle its registration is given and its package its own.
    let mut probe = None;
    hooks.app("probe", &[], |h| probe = Some(h.vault()));
    hooks.own("probe", &["probe".to_string()]);
    let probe = probe.expect("the probe's handle");
    for source in ferrum_app_drive::reports() {
        ferrum_domain::reports::add_source(source);
    }
    let settings = KernelSettings { public_url: Some("https://erp.acme.test".into()), ..Default::default() };
    let k = Kernel::boot(db, catalog, hooks, settings, None).await.expect("boot");
    let store = Arc::new(MemStore::default());
    k.set_file_store(store.clone());
    ferrum_domain::maintenance(&k).await.expect("partitions");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["drive".into(), "comms".into(), "probe".into()],
            settings: Some(json!({"timezone": "America/New_York"})),
        })
        .await
        .expect("tenant");
    let session = k.login("acme", "admin@acme.test", "Correct-Horse-9").await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let t = T { k: k.clone(), tenant, admin: admin.clone() };
    k.insert(
        &admin,
        "DriveSettings",
        obj(json!({"max_upload_mb": 2, "user_quota_mb": 5120, "team_quota_mb": 51200, "trash_days": 30, "max_versions": 3, "allow_public_links": true})),
    )
    .await
    .expect("settings");

    // ───────────── spaces: everyone their own, nobody else's ─────────────
    let (alice_id, alice_ctx) = t.person("alice@acme.test", &["Drive User"]).await;
    let mine = k.insert(&alice_ctx, "DriveSpace", obj(json!({}))).await.expect("alice creates her space through the generic API");
    assert_eq!(mine["owner"], json!("alice@acme.test"));
    assert_eq!(mine["quota_mb"], json!(5120));
    let mine = k.get(&alice_ctx, "DriveSpace", uid(&Value::Object(mine)), false).await.expect("her space");
    let alice = U {
        id: alice_id,
        email: "alice@acme.test".into(),
        ctx: alice_ctx,
        space: uid(&Value::Object(mine.clone())),
        root: mine["root_folder"].as_str().unwrap().parse().unwrap(),
    };
    let bob = t.user("bob@acme.test", &["Drive User"]).await;
    let mut carol = t.user("carol@acme.test", &["Drive User", "Comms User"]).await;
    let frank = t.user("frank@acme.test", &["Drive User"]).await;
    let erin = t.user("erin@acme.test", &["Drive Administrator"]).await;
    let (_, dave) = t.person("dave@acme.test", &["Comms User"]).await;
    let again = t.json(t.site(Some(&bob.ctx), "GET", "/space", &[], &[], vec![]).await.unwrap());
    assert_eq!(uid(&again), bob.space, "opening Drive again finds the same space");
    let e = k.insert(&bob.ctx, "DriveSpace", obj(json!({"owner": "alice@acme.test"}))).await.expect_err("a space for someone else");
    assert_eq!(code(&e), "forbidden");
    assert_eq!(code(&k.insert(&bob.ctx, "DriveSpace", obj(json!({}))).await.expect_err("a second space")), "conflict");
    assert_eq!(code(&t.site(Some(&dave), "GET", "/space", &[], &[], vec![]).await.expect_err("no Drive role")), "forbidden");
    assert_eq!(code(&k.insert(&dave, "DriveSpace", obj(json!({}))).await.expect_err("no Drive role")), "forbidden");
    let spaces = k.list(&bob.ctx, "DriveSpace", &ListQuery::default()).await.unwrap();
    assert_eq!(spaces.rows.len(), 1, "a Drive user lists only their own space");
    assert_eq!(code(&k.get(&bob.ctx, "DriveSpace", alice.space, false).await.expect_err("alice's space")), "not_found");
    let e = k.run_action(&bob.ctx, "DriveSpace", alice.space, "list_folder", json!({})).await.expect_err("acting on alice's space");
    assert_eq!(code(&e), "not_found");
    assert_eq!(code(&k.delete(&admin, "DriveSpace", bob.space, None).await.expect_err("spaces are kept")), "forbidden");

    // ───────────── uploads: types from bytes, names, limits ─────────────
    let report = t.upload(&alice, alice.root, "report.pdf", &png(1000)).await;
    assert_eq!((report["content_type"].as_str(), report["file_type"].as_str(), report["version"].as_i64()), (Some("image/png"), Some("Image"), Some(1)));
    assert_eq!(report["size"], json!(1000));
    assert_eq!(report["permission"], json!("Manage"));
    let report_id = uid(&report);
    let second = t.upload(&alice, alice.root, "report.pdf", b"%PDF-1.7 real pdf").await;
    assert_eq!(second["name"], json!("report (2).pdf"), "keep both: the new file is numbered");
    assert_eq!(second["content_type"], json!("application/pdf"));
    let shouting = t.upload(&alice, alice.root, "REPORT.PDF", b"%PDF-1.7 again").await;
    assert_eq!(shouting["name"], json!("REPORT (3).PDF"), "names clash ignoring case");
    let e = t.no(&alice, "upload", json!({"name": "Report.pdf", "text": "x", "on_conflict": "fail"})).await;
    assert_eq!(code(&e), "conflict");
    let replaced = t.ok(&alice, "upload", json!({"name": "report.pdf", "content_base64": b64(&png(1200)), "on_conflict": "replace"})).await;
    assert_eq!((uid(&replaced), replaced["version"].as_i64(), replaced["size"].as_i64()), (report_id, Some(2), Some(1200)), "replace adds a version");
    let notes = t.ok(&alice, "upload", json!({"name": "notes.md", "text": "# Plan\nship it"})).await;
    assert_eq!(notes["content_type"], json!("text/markdown"));
    let disguised = t.upload(&alice, alice.root, "cute.png", b"<!DOCTYPE html><script>alert(document.cookie)</script>").await;
    assert_eq!(disguised["content_type"], json!("text/html"));
    for bad in ["a/b.txt", "..", "  "] {
        assert_eq!(code(&t.no(&alice, "upload", json!({"name": bad, "text": "x"})).await), "validation_failed", "{bad:?}");
    }
    let objects_before = store.0.lock().unwrap().len();
    let big = vec![b'a'; (2 << 20) + 1];
    let e = t.site(Some(&alice.ctx), "POST", "/upload", &[("name", "big.txt")], &[], big.clone()).await.expect_err("over the upload limit");
    assert_eq!(code(&e), "validation_failed");
    assert_eq!(store.0.lock().unwrap().len(), objects_before, "a refused upload never reaches storage");
    // Raw-body uploads and downloads through the Site, with safe headers.
    let photo = t.json(t.site(Some(&alice.ctx), "POST", "/upload", &[("name", "photo.jpg")], &[], b"\xff\xd8\xff\xe0 a jpeg".to_vec()).await.unwrap());
    let r = t.site(Some(&alice.ctx), "GET", &format!("/files/{}/content", uid(&photo)), &[("inline", "1")], &[], vec![]).await.unwrap();
    assert_eq!((r.content_type.as_str(), &r.body[..]), ("image/jpeg", &b"\xff\xd8\xff\xe0 a jpeg"[..]));
    assert!(header(&r, "content-disposition").unwrap().starts_with("inline; filename=\"photo.jpg\""));
    assert_eq!(header(&r, "x-content-type-options"), Some("nosniff"));
    assert!(header(&r, "content-security-policy").unwrap().contains("sandbox"));
    let r = t.site(Some(&alice.ctx), "GET", &format!("/files/{}/content", uid(&disguised)), &[("inline", "1")], &[], vec![]).await.unwrap();
    assert_eq!(r.content_type, "application/octet-stream", "markup is never served as a page");
    assert!(header(&r, "content-disposition").unwrap().starts_with("attachment;"));
    let r = t.site(Some(&alice.ctx), "GET", &format!("/files/{}/content", uid(&notes)), &[("inline", "1")], &[], vec![]).await.unwrap();
    assert!(header(&r, "content-disposition").unwrap().starts_with("attachment;"), "only images and PDFs show inline");
    let d = t.ok(&alice, "download", json!({"file": uid(&notes)})).await;
    assert_eq!(d["text"], json!("# Plan\nship it"));
    assert_eq!(base64::engine::general_purpose::STANDARD.decode(d["content_base64"].as_str().unwrap()).unwrap(), b"# Plan\nship it");

    // ───────────── folders, listing, paging, breadcrumbs ─────────────
    let projects = t.folder(&alice, alice.root, "Projects").await;
    let q3 = t.folder(&alice, projects, "Q3").await;
    let drafts = t.folder(&alice, q3, "Drafts").await;
    let secret = t.folder(&alice, alice.root, "Secret").await;
    let salary = uid(&t.upload(&alice, secret, "salary.xlsx", b"PK\x03\x04 salaries").await);
    let dup = t.ok(&alice, "create_folder", json!({"name": "projects"})).await;
    assert_eq!(dup["name"], json!("projects (2)"));
    let plan = uid(&t.upload(&alice, q3, "plan.txt", b"one").await);
    t.upload(&alice, drafts, "draft.txt", b"draft").await;
    let root = t.ok(&alice, "list_folder", json!({})).await;
    assert_eq!(root["folders"], json!(3));
    assert_eq!(root["files"], json!(6));
    assert_eq!(names(&root["items"])[..3], ["Projects", "projects (2)", "Secret"], "folders first, by name");
    let page = t.ok(&alice, "list_folder", json!({"limit": 2, "offset": 2})).await;
    assert_eq!(names(&page["items"]), ["Secret", "cute.png"], "pages run from folders into files");
    let by_size = t.ok(&alice, "list_folder", json!({"sort": "size", "order": "desc", "limit": 4})).await;
    assert_eq!(names(&by_size["items"])[3], "report.pdf", "biggest file first after the folders");
    let listing = t.ok(&alice, "list_folder", json!({"folder": drafts})).await;
    assert_eq!(names(&listing["breadcrumbs"]), ["My Folders", "Projects", "Q3", "Drafts"]);
    assert_eq!(code(&t.no(&alice, "list_folder", json!({"sort": "colour"})).await), "validation_failed");

    // ───────────── sharing: inheritance down the tree, never up or sideways ─────────────
    let s = t.ok(&alice, "share", json!({"item": projects, "email": "bob@acme.test", "permission": "View"})).await;
    assert_eq!(s["permission"], json!("View"));
    let bell: i64 =
        t.scalar("select count(*) from notification where tenant_id = $1 and user_id = $2 and title like '%shared \"Projects\"%'", Some(bob.id)).await;
    assert_eq!(bell, 1, "bob is told in the app");
    let mails: Vec<(String, String, String)> = {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let m = sqlx::query_as("select recipients, subject, content from e_communication where tenant_id = $1 order by created_at")
            .bind(tenant)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        m
    };
    assert_eq!(mails.len(), 1, "and by mail, the workspace having the Mail app");
    assert_eq!((mails[0].0.as_str(), mails[0].1.as_str()), ("bob@acme.test", "alice shared a folder with you"));
    assert!(!mails[0].2.contains("Projects"), "mail never names the item (Mail's managers read every message): {}", mails[0].2);
    let in_drafts = t.ok(&bob, "list_folder", json!({"folder": drafts})).await;
    assert_eq!(names(&in_drafts["items"]), ["draft.txt"]);
    assert_eq!(in_drafts["folder"]["permission"], json!("View"));
    assert_eq!(names(&in_drafts["breadcrumbs"]), ["Projects", "Q3", "Drafts"], "breadcrumbs stop at what bob may see");
    let got = t.ok(&bob, "download", json!({"file": plan})).await;
    assert_eq!(got["text"], json!("one"));
    assert_eq!(code(&t.no(&bob, "upload", json!({"folder": q3, "name": "x.txt", "text": "x"})).await), "forbidden", "View cannot upload");
    assert_eq!(code(&t.no(&bob, "rename", json!({"item": plan, "name": "mine.txt"})).await), "forbidden");
    assert_eq!(code(&t.no(&bob, "share", json!({"item": q3, "email": "frank@acme.test"})).await), "forbidden");
    // Everything outside the shared folder answers as if it did not exist — through every path.
    for (action, params) in [
        ("list_folder", json!({"folder": alice.root})),
        ("list_folder", json!({"folder": secret})),
        ("item_info", json!({"item": salary})),
        ("item_info", json!({"item": Uuid::now_v7()})),
        ("download", json!({"file": salary})),
        ("list_versions", json!({"file": salary})),
        ("list_shares", json!({"item": salary})),
        ("list_links", json!({"item": salary})),
        ("create_link", json!({"item": salary})),
        ("activity", json!({"item": secret})),
        ("list_comments", json!({"file": salary})),
        ("star", json!({"item": salary})),
        ("copy", json!({"item": salary, "to": bob.root})),
        ("move", json!({"item": salary, "to": bob.root})),
        ("trash", json!({"item": salary})),
        ("rename", json!({"item": secret, "name": "Mine"})),
        ("share", json!({"item": salary, "email": "bob@acme.test"})),
        ("upload_version", json!({"file": salary, "text": "overwrite"})),
        ("check_out", json!({"file": salary})),
        ("create_folder", json!({"parent": secret, "name": "inside"})),
        ("upload", json!({"folder": secret, "name": "planted.txt", "text": "x"})),
    ] {
        t.hidden(&bob, action, params).await;
    }
    let e = t.site(Some(&bob.ctx), "GET", &format!("/files/{salary}/content"), &[], &[], vec![]).await.expect_err("download through the Site");
    assert_eq!(e.to_string(), "Drive item not found");
    let e = t.site(Some(&bob.ctx), "GET", "/item_info", &[("item", &salary.to_string())], &[], vec![]).await.expect_err("read action through the Site");
    assert_eq!(e.to_string(), "Drive item not found");
    let found = t.ok(&bob, "search", json!({"query": "a"})).await;
    let found_names = names(&found["items"]);
    assert!(found_names.contains(&"draft.txt".to_string()) && found_names.contains(&"plan.txt".to_string()), "{found_names:?}");
    assert!(!found_names.iter().any(|n| n.contains("salary") || n.contains("report") || n == "Secret"), "search never reaches past the share: {found_names:?}");
    assert_eq!(found["items"][found_names.iter().position(|n| n == "draft.txt").unwrap()]["path"], json!("Projects / Q3 / Drafts"));
    let found = t.json(t.site(Some(&bob.ctx), "GET", "/search", &[("query", "salary")], &[], vec![]).await.unwrap());
    assert_eq!(found["items"], json!([]));
    let mine_only = t.ok(&bob, "shared_with_me", json!({})).await;
    assert_eq!(names(&mine_only["items"]), ["Projects"]);
    assert_eq!(mine_only["items"][0]["shared_by"], json!("alice@acme.test"));
    // Activity of a shared folder covers what is inside it, never its surroundings.
    let act = t.ok(&bob, "activity", json!({"item": projects})).await;
    let inside: Vec<Value> = [json!(projects), json!(q3), json!(drafts), json!(plan)].to_vec();
    for a in act["activity"].as_array().unwrap() {
        let item = if a["file"].is_null() { a["folder"].clone() } else { a["file"].clone() };
        assert!(inside.contains(&item) || a["item_name"] == json!("draft.txt"), "activity leaks {a}");
    }
    // Shares of folders bob cannot see are not his to know.
    t.ok(&alice, "share", json!({"item": alice.root, "email": "frank@acme.test", "permission": "View"})).await;
    let who = t.ok(&bob, "list_shares", json!({"item": drafts})).await;
    let shared: Vec<&str> = who["shares"].as_array().unwrap().iter().map(|s| s["email"].as_str().unwrap()).collect();
    assert_eq!(shared, ["bob@acme.test"], "the share of alice's top folder stays hidden from bob");
    assert_eq!(who["shares"][0]["inherited_from"], json!(projects));
    let who = t.ok(&alice, "list_shares", json!({"item": drafts})).await;
    assert_eq!(who["shares"].as_array().unwrap().len(), 2);
    let frank_root = t.ok(&frank, "list_folder", json!({"folder": alice.root})).await;
    assert_eq!(frank_root["folder"]["permission"], json!("View"));
    t.ok(&alice, "unshare", json!({"item": alice.root, "email": "frank@acme.test"})).await;
    t.hidden(&frank, "list_folder", json!({"folder": alice.root})).await;

    // Upgrading the share takes effect at once.
    t.ok(&alice, "share", json!({"item": projects, "email": "bob@acme.test", "permission": "Edit"})).await;
    let bobs = t.ok(&bob, "upload", json!({"folder": q3, "name": "bob.txt", "text": "from bob"})).await;
    assert_eq!(bobs["owner"], json!("alice@acme.test"), "items in alice's folders are hers, charged to her");
    assert_eq!(bobs["permission"], json!("Edit"));
    t.ok(&bob, "star", json!({"item": q3})).await;
    assert_eq!(names(&t.ok(&bob, "starred", json!({})).await["items"]), ["Q3"]);

    // A role share: everyone holding the role, until the role is taken away.
    t.ok(&alice, "share", json!({"item": q3, "role": "Comms User", "permission": "Comment"})).await;
    let c = t.ok(&carol, "add_comment", json!({"file": plan, "body": "Looks good"})).await;
    assert_eq!(c["author"], json!("carol@acme.test"));
    assert_eq!(code(&t.no(&carol, "upload_version", json!({"file": plan, "text": "nope"})).await), "forbidden", "Comment cannot edit");
    t.hidden(&carol, "list_folder", json!({"folder": projects})).await;
    assert_eq!(code(&t.no(&bob, "delete_comment", json!({"comment": uid(&c)})).await), "forbidden", "Edit is not enough to delete others' comments");
    let e = t.no(&carol, "share", json!({"item": q3, "role": "Nonexistent"})).await;
    assert_eq!(code(&e), "forbidden");
    assert_eq!(code(&t.no(&alice, "share", json!({"item": q3, "role": "No Such Role"})).await), "validation_failed");
    let gone = k.create_user(&admin, "gone@acme.test", "Gone", Some("Correct-Horse-9"), &[], false).await.unwrap();
    k.set_user_active(&admin, gone, false).await.unwrap();
    assert_eq!(code(&t.no(&alice, "share", json!({"item": q3, "email": "gone@acme.test"})).await), "validation_failed", "a former colleague is no guest");
    assert_eq!(code(&t.no(&alice, "share", json!({"item": q3, "email": "alice@acme.test"})).await), "validation_failed");
    k.set_user_roles(&admin, carol.id, &["Drive User".to_string()]).await.unwrap();
    t.refresh(&mut carol).await;
    t.hidden(&carol, "list_folder", json!({"folder": q3})).await;
    t.hidden(&carol, "list_comments", json!({"file": plan})).await;
    assert_eq!(t.ok(&carol, "shared_with_me", json!({})).await["items"], json!([]));
    k.set_user_roles(&admin, carol.id, &["Drive User".to_string(), "Comms User".to_string()]).await.unwrap();
    t.refresh(&mut carol).await;
    assert_eq!(t.ok(&carol, "list_comments", json!({"file": plan})).await["comments"][0]["body"], json!("Looks good"));

    // Expiry: a share is worth nothing the moment it expires, and upkeep clears it.
    assert_eq!(code(&t.no(&alice, "share", json!({"item": drafts, "email": "frank@acme.test", "expires_at": "2020-01-01"})).await), "validation_failed");
    let timed = t.ok(&alice, "share", json!({"item": drafts, "email": "frank@acme.test", "permission": "Edit", "expires_at": "2099-12-31"})).await;
    assert_eq!(timed["expires_at"], json!("2100-01-01T05:00:00Z"), "a date means the end of that day where the workspace is");
    t.ok(&frank, "list_folder", json!({"folder": drafts})).await;
    t.exec("update e_drive_share set expires_at = now() - interval '1 minute' where tenant_id = $1 and id = $2", uid(&timed)).await;
    t.hidden(&frank, "list_folder", json!({"folder": drafts})).await;
    t.hidden(&frank, "download", json!({"file": plan})).await;
    assert_eq!(t.ok(&frank, "search", json!({"query": "draft"})).await["items"], json!([]));
    ferrum_app_drive::maintenance(&k, tenant).await.expect("upkeep");
    assert_eq!(t.scalar("select count(*) from e_drive_share where tenant_id = $1 and id = $2", Some(uid(&timed))).await, 0);
    let expired = t.scalar("select count(*) from e_drive_activity where tenant_id = $1 and folder = $2 and action = 'Share Expired'", Some(drafts)).await;
    assert_eq!(expired, 1);

    // ── run for a person through the gate ──
    // Another app's call (Kernel::call_tx) and a configured action's effects run Drive's actions as the system acting for
    // a person, a context shaped as `elevated` makes it: Drive applies that person's own sharing, as if they had called.
    // Work with no person behind it keeps the system's reach. Each check names its test; all are said at the end.
    let acting = |u: &U| ferrum_domain::util::elevated(&u.ctx);
    let ended = |r: ferrum_kernel::Result<Value>| r.map_err(|e| e.to_string());
    let not_found: Result<Value, String> = Err("Drive item not found".into());
    let mut wider: Vec<String> = Vec::new();
    // a_call_for_a_person_does_not_open_what_they_cannot: Alice's salary file and top folder were never Bob's.
    let unseen = [
        ("download", json!({"file": salary})),
        ("item_info", json!({"item": salary})),
        ("list_versions", json!({"file": salary})),
        ("list_folder", json!({"folder": alice.root})),
    ];
    for (action, params) in &unseen {
        let got = ended(k.run_action(&acting(&bob), "DriveSpace", bob.space, action, params.clone()).await);
        if got != not_found {
            wider.push(format!("a_call_for_a_person_does_not_open_what_they_cannot: {action} {params} gave {got:?}"));
        }
    }
    // a_call_for_a_person_changes_only_what_they_may: a file Bob may view.
    let memo = uid(&t.upload(&alice, alice.root, "memo.txt", b"for bob to read").await);
    t.ok(&alice, "share", json!({"item": memo, "email": "bob@acme.test", "permission": "View"})).await;
    let read = ended(k.run_action(&acting(&bob), "DriveSpace", bob.space, "download", json!({"file": memo})).await);
    if read.as_ref().map(|r| r["text"].clone()) != Ok(json!("for bob to read")) {
        wider.push(format!("a_call_for_a_person_changes_only_what_they_may: download gave {read:?}"));
    }
    for (action, params) in [
        ("upload_version", json!({"file": memo, "text": "changed"})),
        ("rename", json!({"item": memo, "name": "mine.txt"})),
        ("trash", json!({"item": memo})),
        ("share", json!({"item": memo, "email": "frank@acme.test", "permission": "View"})),
    ] {
        let got = ended(k.run_action(&acting(&bob), "DriveSpace", bob.space, action, params.clone()).await);
        let own = ended(t.act(&bob, action, params).await);
        if own.is_ok() || got != own {
            wider.push(format!("a_call_for_a_person_changes_only_what_they_may: {action} gave {got:?}, bob's own call {own:?}"));
        }
    }
    // a_call_for_a_person_runs_on_their_own_space
    let got = k.run_action(&acting(&bob), "DriveSpace", alice.space, "usage", json!({})).await;
    if !matches!(got, Err(Error::Forbidden(_))) {
        wider.push(format!("a_call_for_a_person_runs_on_their_own_space: usage of alice's space gave {got:?}"));
    }
    // a_drive_administrator_acted_for_keeps_their_reach: Erin (Drive Administrator) and the workspace's administrator.
    let boss_space = uid(&t.json(t.site(Some(&admin), "GET", "/space", &[], &[], vec![]).await.expect("the administrator's space")));
    for (ctx, space) in [(&erin.ctx, erin.space), (&admin, boss_space)] {
        for (action, params) in &unseen {
            let got = k.run_action(&ferrum_domain::util::elevated(ctx), "DriveSpace", space, action, params.clone()).await;
            if got.is_err() {
                wider.push(format!("a_drive_administrator_acted_for_keeps_their_reach: {} {action} gave {got:?}", ctx.email));
            }
        }
    }
    // the_system_with_no_person_reaches_every_file (upkeep, the leaver sink, public links and live documents work so).
    let system = Ctx::system(tenant, k.registry.schema(tenant).await.unwrap());
    let got = ended(k.run_action(&system, "DriveSpace", alice.space, "item_info", json!({"item": salary})).await);
    if got.as_ref().map(|i| i["name"].clone()) != Ok(json!("salary.xlsx")) {
        wider.push(format!("the_system_with_no_person_reaches_every_file: {got:?}"));
    }
    // every_action_for_a_person_ends_as_their_own_call: each action of a Drive Space, naming what Bob may not open or
    // doing what only administrators do, ends for Bob as his own call ends: run with the gate's context (as an effect runs
    // it), and through the gate as another app's call with the parameters the action declares.
    let lapsed = uid(&t.upload(&alice, secret, "old salary.xlsx", b"PK\x03\x04 old").await);
    t.ok(&alice, "trash", json!({"item": lapsed})).await;
    let link = uid(&t.ok(&alice, "create_link", json!({"item": salary})).await);
    let remark = uid(&t.ok(&alice, "add_comment", json!({"file": salary, "body": "for me"})).await);
    let planted = t.k.store_file(&alice.ctx, None, "planted.bin", "text/plain", b"alice's").await.expect("stored")["id"].as_str().unwrap().to_string();
    let every = [
        ("list_folder", json!({"folder": secret})),
        ("search", json!({"query": "salary"})),
        ("recent", json!({})),
        ("starred", json!({})),
        ("shared_with_me", json!({})),
        ("list_trash", json!({})),
        ("usage", json!({})),
        ("item_info", json!({"item": salary})),
        ("list_versions", json!({"file": salary})),
        ("download", json!({"file": salary})),
        ("list_shares", json!({"item": salary})),
        ("list_links", json!({"item": salary})),
        ("activity", json!({"item": secret})),
        ("list_comments", json!({"file": salary})),
        ("upload", json!({"folder": secret, "name": "planted.txt", "text": "x"})),
        ("upload_version", json!({"file": salary, "text": "overwritten"})),
        ("adopt", json!({"file": planted, "name": "planted.bin"})),
        ("editor_lock", json!({"file": salary, "lock": "browser:planted", "op": "refresh"})),
        ("create_folder", json!({"parent": secret, "name": "inside"})),
        ("create_team_folder", json!({"name": "Bob's own"})),
        ("add_team_member", json!({"folder": secret, "member": "bob@acme.test", "role": "Manager"})),
        ("remove_team_member", json!({"folder": secret, "member": "alice@acme.test"})),
        ("set_team_quota", json!({"folder": secret, "quota_mb": 1})),
        ("rename", json!({"item": salary, "name": "mine.xlsx"})),
        ("set_colour", json!({"folder": secret, "colour": "#ff0000"})),
        ("set_focal_point", json!({"file": salary, "x": 0.5, "y": 0.5})),
        ("transfer_ownership", json!({"item": salary, "to": "bob@acme.test"})),
        ("move", json!({"item": salary, "to": bob.root})),
        ("copy", json!({"item": salary, "to": bob.root})),
        ("trash", json!({"item": salary})),
        ("restore", json!({"item": lapsed})),
        ("delete_forever", json!({"item": lapsed})),
        ("empty_trash", json!({})),
        ("check_out", json!({"file": salary})),
        ("check_in", json!({"file": salary})),
        ("restore_version", json!({"file": salary, "version": 1})),
        ("keep_version", json!({"file": salary, "version": 1, "kept": true})),
        ("share", json!({"item": salary, "email": "bob@acme.test", "permission": "Manage"})),
        ("unshare", json!({"item": salary, "email": "alice@acme.test"})),
        ("create_link", json!({"item": salary})),
        ("revoke_link", json!({"link": link})),
        ("star", json!({"item": salary})),
        ("unstar", json!({"item": salary})),
        ("add_comment", json!({"file": salary, "body": "seen it"})),
        ("resolve_comment", json!({"comment": remark})),
        ("delete_comment", json!({"comment": remark})),
        ("request_access", json!({"item": salary})),
        ("create_document", json!({"title": "Planted", "folder": secret})),
        ("read_document", json!({"file": salary})),
        ("append_to_document", json!({"file": salary, "markdown": "planted"})),
        ("list_templates", json!({})),
        ("create_from_template", json!({"template": "budget", "folder": secret})),
        ("save_as_template", json!({"file": salary})),
        ("delete_template", json!({"template": "budget"})),
    ];
    let declared = space_actions();
    let mut tried: Vec<&str> = every.iter().map(|(a, _)| *a).collect();
    let mut all: Vec<&str> = declared.iter().map(|(a, _)| a.as_str()).collect();
    tried.sort_unstable();
    all.sort_unstable();
    assert_eq!(tried, all, "every action of a Drive Space is tried");
    for (action, params) in &every {
        let own = ended(t.act(&bob, action, params.clone()).await);
        let got = ended(k.run_action(&acting(&bob), "DriveSpace", bob.space, action, params.clone()).await);
        if got != own {
            wider.push(format!("every_action_for_a_person_ends_as_their_own_call: {action} with the gate's context gave {got:?}, bob's own call {own:?}"));
        }
        let asks = &declared.iter().find(|(a, _)| a == action).expect("declared").1;
        let given: Map<String, Value> = params.as_object().unwrap().iter().filter(|(p, _)| asks.contains(p)).map(|(p, v)| (p.clone(), v.clone())).collect();
        let own = ended(t.act(&bob, action, Value::Object(given.clone())).await);
        let call = Invocation::new(format!("drive.drive_space.{action}"), json!({"id": bob.space, "params": given})).key(format!("for-bob-{action}"));
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let got = ended(k.call_tx(&probe, &bob.ctx, &mut tx, &call).await.map(|r| r.result));
        tx.commit().await.unwrap();
        if got != own {
            wider.push(format!("every_action_for_a_person_ends_as_their_own_call: {action} through the gate gave {got:?}, bob's own call {own:?}"));
        }
    }
    assert!(wider.is_empty(), "a call made for a person reaches what they reach, no more:\n{}", wider.join("\n"));
    // What the checks made goes: the rest of the scenario counts Alice's trash, links and comments.
    t.ok(&alice, "delete_forever", json!({"item": lapsed})).await;
    t.ok(&alice, "revoke_link", json!({"link": link})).await;
    t.ok(&alice, "delete_comment", json!({"comment": remark})).await;
    t.k.remove_file(&alice.ctx, planted.parse().unwrap()).await.expect("removed");

    // ───────────── the generic records API, files API, collaboration, audit, reports: closed ─────────────
    for entity in ["DriveFolder", "DriveFile", "DriveFileVersion", "DriveShare", "DriveLink", "DriveActivity", "DriveComment", "DriveStar"] {
        let q = ListQuery { search: Some("plan".into()), ..Default::default() };
        assert_eq!(code(&k.list(&bob.ctx, entity, &q).await.expect_err(entity)), "forbidden", "{entity}");
        assert_eq!(code(&k.list(&dave, entity, &ListQuery::default()).await.expect_err(entity)), "forbidden", "{entity}");
    }
    assert_eq!(code(&k.get(&bob.ctx, "DriveFile", plan, true).await.expect_err("get")), "forbidden");
    assert_eq!(code(&k.audit_trail(&bob.ctx, "DriveFile", plan).await.expect_err("audit")), "forbidden");
    assert_eq!(code(&k.comments(&bob.ctx, "DriveFile", plan).await.expect_err("comments")), "forbidden");
    assert_eq!(code(&k.attachments(&bob.ctx, "DriveFile", plan).await.expect_err("attachments")), "forbidden");
    assert_eq!(code(&k.tags(&bob.ctx, "DriveFile", plan).await.expect_err("tags")), "forbidden");
    assert!(k.set_tags(&bob.ctx, "DriveFile", plan, &["mine".to_string()]).await.is_err());
    let object: Uuid = {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let o: String = sqlx::query_scalar("select stored_file from e_drive_file_version where tenant_id = $1 and file = $2")
            .bind(tenant)
            .bind(plan)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        o.parse().unwrap()
    };
    assert!(k.read_file(&bob.ctx, object).await.is_err(), "the platform's file download applies Drive File's rules");
    assert!(k.read_file(&alice.ctx, object).await.is_err(), "even for the owner: Drive serves its own files");
    assert!(k.delete_file(&alice.ctx, object).await.is_err(), "nobody deletes a version's bytes behind Drive's back");
    assert!(k.read_file(&admin, object).await.is_ok(), "administrators read everything");
    let e = k.insert(&admin, "DriveFile", obj(json!({"name": "forged.txt", "folder": alice.root}))).await.expect_err("direct write");
    assert_eq!(code(&e), "forbidden");
    assert_eq!(code(&k.update(&admin, "DriveFile", plan, obj(json!({"name": "forged.txt"})), None).await.expect_err("direct edit")), "forbidden");
    assert_eq!(code(&k.delete(&admin, "DriveFolder", q3, None).await.expect_err("direct delete")), "forbidden");
    // kernel_deletes_of_drive_files_are_refused_even_for_the_system: Drive deletes its folders, files and versions
    // itself, with their stored bytes and the space's usage; a kernel delete (a retention rule's, say) would leave both.
    let version: Uuid = {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let v = sqlx::query_scalar("select id from e_drive_file_version where tenant_id = $1 and file = $2 limit 1")
            .bind(tenant)
            .bind(plan)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        v
    };
    let as_system = Ctx::system(tenant, k.registry.schema(tenant).await.unwrap());
    for (entity, id) in [("DriveFileVersion", version), ("DriveFile", plan), ("DriveFolder", q3)] {
        let refused = k.delete(&as_system, entity, id, None).await.expect_err(entity);
        assert_eq!((code(&refused), refused.to_string().contains("Delete Forever")), ("forbidden", true), "{entity}: {refused}");
    }
    let none: HashMap<String, String> = HashMap::new();
    assert_eq!(code(&ferrum_domain::reports::run(&k, &bob.ctx, "drive_largest_files", &none).await.expect_err("reports")), "forbidden");
    let all_files = k.list(&erin.ctx, "DriveFile", &ListQuery { limit: Some(500), ..Default::default() }).await.unwrap();
    assert!(all_files.rows.len() >= 9, "Drive administrators read everything");
    let erin_sees = t.ok(&erin, "list_folder", json!({"folder": secret})).await;
    assert_eq!(names(&erin_sees["items"]), ["salary.xlsx"]);

    // ───────────── team folders ─────────────
    assert_eq!(code(&t.no(&alice, "create_team_folder", json!({"name": "Engineering"})).await), "forbidden");
    let team = t
        .ok(
            &erin,
            "create_team_folder",
            json!({"name": "Engineering", "quota_mb": 1, "members": [
                {"member": "alice@acme.test", "role": "Manager"}, {"member": "bob@acme.test", "role": "Editor"}, {"member": "frank@acme.test", "role": "Viewer"}]}),
        )
        .await;
    let eng = uid(&team["folder"]);
    let invited =
        t.scalar("select count(*) from e_communication where tenant_id = $1 and subject = 'erin added you to a team folder' and $2::uuid is null", None).await;
    assert_eq!(invited, 3, "each new member is told");
    assert_eq!(code(&t.no(&erin, "create_team_folder", json!({"name": "engineering"})).await), "conflict");
    let e = t.no(&erin, "create_team_folder", json!({"name": "Ops", "members": [{"member": "ghost@acme.test"}]})).await;
    assert_eq!(code(&e), "validation_failed");
    // `members` is a declared list of rows (the gate, MCP and the API document it and refuse what it does not declare): a row key it
    // does not declare, a role outside its options, a row without its member and more than 500 rows never reach the handler, and
    // nothing is made.
    let declared = space_actions().into_iter().find(|(a, _)| a == "create_team_folder").expect("declared").1;
    assert!(declared.contains(&"members".to_string()), "create_team_folder declares members");
    let too_many: Vec<Value> = (0..501).map(|i| json!({"member": format!("m{i}@acme.test")})).collect();
    for (bad, why) in [
        (json!([{"member": "bob@acme.test", "note": "hello"}]), "a row key it does not declare"),
        (json!([{"member": "bob@acme.test", "role": "Boss"}]), "a role outside the options"),
        (json!([{"role": "Viewer"}]), "a row without its member"),
        (json!("bob@acme.test"), "a text where a list is"),
        (json!(too_many), "more than 500 rows"),
    ] {
        let e = t.no(&erin, "create_team_folder", json!({"name": "Declared", "members": bad})).await;
        assert_eq!(code(&e), "validation_failed", "{why}: {e:?}");
    }
    assert_eq!(
        t.scalar("select count(*) from e_drive_folder where tenant_id = $1 and name = 'Declared' and $2::uuid is null", None).await,
        0,
        "a refused list makes nothing"
    );
    let spec = t.upload(&bob, eng, "spec.txt", &vec![b's'; 400_000]).await;
    assert_eq!(spec["owner"], Value::Null);
    assert_eq!(spec["team"], json!(eng));
    assert_eq!(t.used(eng).await, 400_000, "team files count against the team folder");
    assert_eq!(t.used(bob.space).await, 0, "not against the uploader");
    assert_eq!(code(&t.no(&frank, "upload", json!({"folder": eng, "name": "f.txt", "text": "x"})).await), "forbidden", "Viewers only read");
    assert_eq!(t.ok(&frank, "download", json!({"file": uid(&spec)})).await["size"], json!(400_000));
    let e = t.no(&bob, "upload", json!({"folder": eng, "name": "big.bin", "content_base64": b64(&vec![0u8; 700_000])})).await;
    assert!(e.to_string().contains("storage quota exceeded: this team folder uses 0.4 of 1 MB"), "{e}");
    assert_eq!(code(&t.no(&alice, "set_team_quota", json!({"folder": eng, "quota_mb": 100})).await), "forbidden", "quotas are for administrators");
    t.ok(&erin, "set_team_quota", json!({"folder": eng, "quota_mb": 10})).await;
    t.ok(&alice, "add_team_member", json!({"folder": eng, "member": "carol@acme.test", "role": "Commenter"})).await;
    t.ok(&carol, "add_comment", json!({"file": uid(&spec), "body": "Which version?"})).await;
    t.ok(&alice, "remove_team_member", json!({"folder": eng, "member": "frank@acme.test"})).await;
    t.hidden(&frank, "download", json!({"file": uid(&spec)})).await;
    assert_eq!(code(&t.no(&bob, "add_team_member", json!({"folder": eng, "member": "frank@acme.test"})).await), "forbidden", "Editors cannot manage members");
    assert_eq!(code(&t.no(&alice, "trash", json!({"item": eng})).await), "forbidden", "only administrators trash team folders");
    let usage = t.ok(&bob, "usage", json!({})).await;
    assert_eq!(usage["teams"][0]["name"], json!("Engineering"));
    assert_eq!(usage["teams"][0]["permission"], json!("Edit"));
    assert_eq!(usage["teams"][0]["used_bytes"], json!(400_000));
    // Screens learn whether to offer administration, and the limits to tell people about.
    assert_eq!(
        (usage["admin"].clone(), usage["limits"]["max_upload_bytes"].clone(), usage["limits"]["trash_days"].clone()),
        (json!(false), json!(2 << 20), json!(30))
    );
    assert_eq!(t.ok(&erin, "usage", json!({})).await["admin"], json!(true));
    let who = t.ok(&carol, "list_shares", json!({"item": uid(&spec)})).await;
    assert_eq!(who["team"]["members"].as_array().unwrap().len(), 3);

    // ───────────── versions, restore, pruning, check-out ─────────────
    let used0 = t.used(alice.space).await;
    t.ok(&alice, "upload_version", json!({"file": plan, "text": "two"})).await;
    t.ok(&alice, "upload_version", json!({"file": plan, "text": "three", "comment": "final"})).await;
    let v = t.ok(&alice, "list_versions", json!({"file": plan})).await;
    let nos: Vec<i64> = v["versions"].as_array().unwrap().iter().map(|x| x["version"].as_i64().unwrap()).collect();
    assert_eq!(nos, [3, 2, 1]);
    assert_eq!(v["versions"][0]["comment"], json!("final"));
    assert_eq!(t.used(alice.space).await, used0 + 3 + 5);
    let restored = t.ok(&alice, "restore_version", json!({"file": plan, "version": 1})).await;
    assert_eq!(restored["version"], json!(4));
    assert_eq!(t.ok(&alice, "download", json!({"file": plan})).await["text"], json!("one"));
    let v = t.ok(&alice, "list_versions", json!({"file": plan})).await;
    let nos: Vec<i64> = v["versions"].as_array().unwrap().iter().map(|x| x["version"].as_i64().unwrap()).collect();
    assert_eq!(nos, [4, 3, 2], "three versions are kept: the oldest went");
    assert_eq!(v["versions"][0]["comment"], json!("Restored from version 1"));
    assert_eq!(t.used(alice.space).await, used0 + 3 + 5 + 3 - 3, "the pruned version is refunded");
    let r = t.site(Some(&alice.ctx), "GET", &format!("/files/{plan}/content"), &[("version", "2")], &[], vec![]).await.unwrap();
    assert_eq!(r.body, b"two");
    let raw = t.site_raw(Some(&alice.ctx), "GET", &format!("/files/{plan}/content"), &[("version", "2")], &[], vec![]).await.unwrap();
    assert!(
        raw.body.is_empty() && raw.headers.iter().any(|(k, _)| k == ferrum_kernel::hooks::STREAM_FILE_HEADER),
        "a stored version is streamed, never read whole here"
    );
    assert_eq!(code(&t.no(&alice, "download", json!({"file": plan, "version": 1})).await), "not_found");
    // Check-out: bob reserves the file; nobody else changes it until he checks it in.
    let co = t.ok(&bob, "check_out", json!({"file": plan})).await;
    assert_eq!(co["locked_by"], json!("bob@acme.test"));
    let e = t.no(&alice, "upload_version", json!({"file": plan, "text": "alice's edit"})).await;
    assert_eq!(code(&e), "conflict");
    assert!(e.to_string().contains("checked out by bob@acme.test"));
    assert_eq!(code(&t.no(&alice, "rename", json!({"item": plan, "name": "p.txt"})).await), "conflict");
    assert_eq!(code(&t.no(&alice, "trash", json!({"item": plan})).await), "conflict");
    let r = t
        .site(Some(&bob.ctx), "POST", &format!("/files/{plan}/versions"), &[("check_in", "1"), ("comment", "bob's take")], &[], b"bob's version".to_vec())
        .await
        .unwrap();
    let checked_in = t.json(r);
    assert_eq!((checked_in["version"].as_i64(), &checked_in["locked_by"]), (Some(5), &Value::Null));
    t.ok(&bob, "check_out", json!({"file": plan})).await;
    assert_eq!(code(&t.no(&alice, "check_in", json!({"file": plan})).await), "conflict", "only the holder checks in");
    let forced = t.ok(&alice, "check_in", json!({"file": plan, "force": true})).await;
    assert_eq!(forced["locked_by"], Value::Null);
    let log = t.ok(&alice, "activity", json!({"item": plan})).await;
    let actions: Vec<&str> = log["activity"].as_array().unwrap().iter().map(|a| a["action"].as_str().unwrap()).collect();
    assert_eq!(&actions[..3], ["Check In", "Check Out", "Check In"]);
    assert_eq!(log["activity"][0]["details"]["forced_from"], json!("bob@acme.test"));

    // ── what other apps are told of a file ──
    // Another app asks, through the gate, what a file is now and which stored file holds a version of it
    // (`drive.drive_file.facts`), and hears of new versions and of files deleted for good (`drive.file_changed`,
    // `drive.files_removed`): ids and facts, no name and no person. Each check is named after its test; all are said
    // at the end.
    let ask = |ctx: &Ctx, capability: &'static str, input: Value| {
        let (k, probe, ctx) = (&k, &probe, ctx.clone());
        async move {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let r = k.call_tx(probe, &ctx, &mut tx, &Invocation::new(capability, input)).await.map(|r| r.result);
            tx.commit().await.unwrap();
            r
        }
    };
    let system = Ctx::system(tenant, k.registry.schema(tenant).await.unwrap());
    let stored = |at: Value| {
        let (k, system) = (&k, &system);
        async move {
            let id: Uuid = at.as_str().and_then(|s| s.parse().ok()).ok_or_else(|| format!("no stored file in {at}"))?;
            k.read_file(system, id).await.map(|f| f.2).map_err(|e| e.to_string())
        }
    };
    let changed = |file: Uuid| {
        let t = &t;
        async move {
            t.scalar("select count(*) from outbox where tenant_id = $1 and topic = 'drive.file_changed' and payload->>'file' = $2::text", Some(file)).await
        }
    };
    let mut untold: Vec<String> = Vec::new();
    // a_new_version_is_announced_once_per_version: none for a new file, one for its next version, none for a rename.
    let told = uid(&t.upload(&alice, alice.root, "told.txt", b"one").await);
    let new_file = changed(told).await;
    t.ok(&alice, "upload_version", json!({"file": told, "text": "two"})).await;
    let new_version = changed(told).await;
    let which = "select coalesce(max((payload->>'version_no')::bigint), 0) from outbox where tenant_id = $1 and topic = 'drive.file_changed' and payload->>'file' = $2::text";
    let numbered = t.scalar(which, Some(told)).await;
    t.ok(&alice, "rename", json!({"item": told, "name": "told again.txt"})).await;
    let renamed = changed(told).await;
    if (new_file, new_version, numbered, renamed) != (0, 1, 2, 1) {
        untold.push(format!(
            "a_new_version_is_announced_once_per_version: (new file, new version, its number, rename) {:?}",
            (new_file, new_version, numbered, renamed)
        ));
    }
    // facts_answer_the_current_version_and_its_stored_file
    match ask(&system, "drive.drive_file.facts", json!({"id": told})).await {
        Ok(f) => {
            let digest = json!(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"two")));
            let bytes = stored(f["stored_file"].clone()).await;
            if (f["version_no"].as_i64(), f["size"].as_i64(), f["trashed"].as_bool(), &f["sha256"], &f["version"])
                != (Some(2), Some(3), Some(false), &digest, &Value::Null)
                || bytes.as_deref() != Ok(&b"two"[..])
            {
                untold.push(format!("facts_answer_the_current_version_and_its_stored_file: {f}, stored {bytes:?}"));
            }
        }
        Err(e) => untold.push(format!("facts_answer_the_current_version_and_its_stored_file: {e}")),
    }
    match ask(&system, "drive.drive_file.facts", json!({"id": told, "params": {"version": 1}})).await {
        Ok(f) => {
            let bytes = stored(f["version"]["stored_file"].clone()).await;
            if (f["version_no"].as_i64(), f["version"]["version_no"].as_i64()) != (Some(2), Some(1)) || bytes.as_deref() != Ok(&b"one"[..]) {
                untold.push(format!("facts_answer_the_current_version_and_its_stored_file (version 1): {f}, stored {bytes:?}"));
            }
        }
        Err(e) => untold.push(format!("facts_answer_the_current_version_and_its_stored_file (version 1): {e}")),
    }
    let e = ask(&system, "drive.drive_file.facts", json!({"id": told, "params": {"version": "two"}})).await;
    if !matches!(&e, Err(e) if code(e) == "validation_failed") {
        untold.push(format!("facts_answer_the_current_version_and_its_stored_file (a version that is no number): {e:?}"));
    }
    // facts_of_a_pruned_version_are_null: plan.txt keeps three versions; its first went.
    match ask(&system, "drive.drive_file.facts", json!({"id": plan, "params": {"version": 1}})).await {
        Ok(f) if f["version"].is_null() && f["stored_file"].is_string() => {}
        other => untold.push(format!("facts_of_a_pruned_version_are_null: {other:?}")),
    }
    // facts_are_refused_without_the_right: among people, Drive Administrators and administrators only.
    let bobs = k.run_action(&bob.ctx, "DriveFile", told, "facts", json!({})).await;
    let erins = k.run_action(&erin.ctx, "DriveFile", told, "facts", json!({})).await;
    if !matches!(&bobs, Err(e) if code(e) == "forbidden") || erins.as_ref().map(|f| f["version_no"].clone()).ok() != Some(json!(2)) {
        untold.push(format!("facts_are_refused_without_the_right: bob {bobs:?}, erin {erins:?}"));
    }
    // the_capability_is_in_the_catalog_with_its_contract
    let effect = k.capability(&admin, "drive.drive_file.facts").map(|c| format!("{:?}", c.effect));
    if effect.as_deref().ok() != Some("Query") {
        untold.push(format!("the_capability_is_in_the_catalog_with_its_contract: {effect:?}"));
    }
    // item_info_is_asked_through_the_gate_for_a_person
    let spaces = ask(&bob.ctx, "drive.drive_space.list", json!({"filters": [["owner", "eq", "bob@acme.test"]]})).await;
    let his = uid(&t.upload(&bob, bob.root, "his.txt", b"mine").await);
    let info = ask(&bob.ctx, "drive.drive_space.item_info", json!({"id": bob.space, "params": {"item": his}})).await;
    let hers = ask(&bob.ctx, "drive.drive_space.item_info", json!({"id": bob.space, "params": {"item": salary}})).await;
    let odd = ask(&bob.ctx, "drive.drive_space.item_info", json!({"id": bob.space, "params": {"item": his, "x": 1}})).await;
    if spaces.as_ref().ok().and_then(Value::as_array).map(|s| s.iter().map(uid).collect::<Vec<_>>()) != Some(vec![bob.space])
        || info.as_ref().map(|i| i["name"].clone()).ok() != Some(json!("his.txt"))
        || hers.as_ref().map_err(ToString::to_string).err().as_deref() != Some("Drive item not found")
        || !matches!(&odd, Err(e) if code(e) == "validation_failed")
    {
        untold.push(format!("item_info_is_asked_through_the_gate_for_a_person: {spaces:?} / {info:?} / {hers:?} / {odd:?}"));
    }
    // facts_say_when_a_file_is_in_the_trash; files_deleted_for_good_are_announced
    let bin = t.folder(&alice, alice.root, "Bin").await;
    let (inside, beside) = (uid(&t.upload(&alice, bin, "inside.txt", b"in").await), uid(&t.upload(&alice, bin, "beside.txt", b"by").await));
    let trashed = |file: Uuid| {
        let (ask, system) = (&ask, &system);
        async move { ask(system, "drive.drive_file.facts", json!({"id": file})).await.map(|f| f["trashed"].clone()).map_err(|e| e.to_string()) }
    };
    t.ok(&alice, "trash", json!({"item": inside})).await;
    let alone = trashed(inside).await;
    t.ok(&alice, "restore", json!({"item": inside})).await;
    let back = trashed(inside).await;
    t.ok(&alice, "trash", json!({"item": bin})).await;
    let within = (trashed(inside).await, trashed(beside).await);
    if (alone.clone(), back.clone(), within.clone()) != (Ok(json!(true)), Ok(json!(false)), (Ok(json!(true)), Ok(json!(true)))) {
        untold.push(format!("facts_say_when_a_file_is_in_the_trash: trashed {alone:?}, restored {back:?}, in a trashed folder {within:?}"));
    }
    t.ok(&alice, "delete_forever", json!({"item": bin})).await;
    let both = format!(
        "select count(*) from outbox where tenant_id = $1 and topic = 'drive.files_removed' and payload->'files' ? $2::text and payload->'files' ? '{beside}'"
    );
    let removed = t.scalar(&both, Some(inside)).await;
    let after = ask(&system, "drive.drive_file.facts", json!({"id": inside})).await;
    if removed != 1 || !matches!(&after, Err(e) if code(e) == "not_found") {
        untold.push(format!("files_deleted_for_good_are_announced: {removed} events naming both; the facts of one now {after:?}"));
    }
    assert!(untold.is_empty(), "what other apps are told of a file:\n{}", untold.join("\n"));

    // ───────────── moves: cycles refused, inheritance follows the place, bytes follow the payer ─────────────
    let e = t.no(&alice, "move", json!({"item": projects, "to": drafts})).await;
    assert!(e.to_string().contains("cannot be moved into itself"), "{e}");
    assert_eq!(code(&t.no(&alice, "move", json!({"item": projects, "to": projects})).await), "invalid");
    assert_eq!(code(&t.no(&alice, "move", json!({"item": alice.root, "to": projects})).await), "invalid");
    t.upload(&alice, alice.root, "plan.txt", b"another plan").await;
    assert_eq!(code(&t.no(&alice, "move", json!({"item": plan, "to": alice.root})).await), "conflict", "a taken name is refused on move");
    let moved = t.ok(&alice, "move", json!({"item": q3, "to": alice.root})).await;
    assert_eq!(moved["parent"], json!(alice.root));
    assert_eq!(names(&t.ok(&alice, "list_folder", json!({"folder": drafts})).await["breadcrumbs"]), ["My Folders", "Q3", "Drafts"]);
    t.hidden(&bob, "list_folder", json!({"folder": q3})).await;
    t.hidden(&bob, "download", json!({"file": plan})).await;
    assert_eq!(t.ok(&bob, "starred", json!({})).await["items"], json!([]), "a star does not keep access");
    let recent: Vec<String> = names(&t.ok(&bob, "recent", json!({})).await["items"]);
    assert!(!recent.contains(&"plan.txt".to_string()), "nor does having worked on it: {recent:?}");
    t.ok(&carol, "list_folder", json!({"folder": drafts})).await; // the role share on Q3 moved with it
    t.consistent().await;
    let (alice_before, team_before) = (t.used(alice.space).await, t.used(eng).await);
    let plan_bytes = t.scalar("select coalesce(sum(size), 0)::bigint from e_drive_file_version where tenant_id = $1 and file = $2", Some(plan)).await;
    let into_team = t.ok(&alice, "move", json!({"item": plan, "to": eng})).await;
    assert_eq!((&into_team["owner"], &into_team["team"]), (&Value::Null, &json!(eng)));
    assert_eq!(t.used(alice.space).await, alice_before - plan_bytes);
    assert_eq!(t.used(eng).await, team_before + plan_bytes);
    let q3_bytes = t.scalar("select coalesce(sum(v.size), 0)::bigint from e_drive_file_version v join e_drive_file f on f.id = v.file where v.tenant_id = $1 and f.ancestors ? $2::text", Some(q3)).await;
    t.ok(&alice, "move", json!({"item": q3, "to": eng})).await;
    assert_eq!(t.used(eng).await, team_before + plan_bytes + q3_bytes, "a folder moves with every version inside it");
    t.consistent().await;
    t.ok(&alice, "move", json!({"item": q3, "to": alice.root})).await;
    t.consistent().await;
    // Two people moving two folders into each other at once: one wins, the other is refused.
    let race = t.folder(&alice, alice.root, "Race").await;
    let (a, b) = (t.folder(&alice, race, "A").await, t.folder(&alice, race, "B").await);
    t.ok(&alice, "share", json!({"item": race, "email": "bob@acme.test", "permission": "Edit"})).await;
    let (k1, k2) = (k.clone(), k.clone());
    let (u1, u2) = (alice.clone(), bob.clone());
    let one = tokio::spawn(async move { k1.run_action(&u1.ctx, "DriveSpace", u1.space, "move", json!({"item": a, "to": b})).await });
    let two = tokio::spawn(async move { k2.run_action(&u2.ctx, "DriveSpace", u2.space, "move", json!({"item": b, "to": a})).await });
    let (one, two) = (one.await.unwrap(), two.await.unwrap());
    assert!(one.is_ok() != two.is_ok(), "exactly one of the crossing moves succeeds: {one:?} {two:?}");
    let parents = t.scalar("select count(*) from e_drive_folder where tenant_id = $1 and parent = $2", Some(race)).await;
    assert_eq!(parents, 1, "one folder is inside the other, no cycle");
    let e = t.no(&bob, "move", json!({"item": a, "to": bob.root})).await;
    assert_eq!(code(&e), "forbidden", "an editor cannot carry alice's folder off into his own space");
    t.ok(&bob, "copy", json!({"item": a, "to": bob.root})).await; // a copy is his to keep
    t.consistent().await;

    // ───────────── copies ─────────────
    let used_before = t.used(alice.space).await;
    let copy = t.ok(&alice, "copy", json!({"item": q3, "to": alice.root})).await;
    assert_eq!(copy["name"], json!("Q3 (2)"));
    let copied = t.ok(&alice, "list_folder", json!({"folder": uid(&copy)})).await;
    assert_eq!(names(&copied["items"]), ["Drafts", "bob.txt"]);
    let copied_drafts = uid(&copied["items"][0]);
    assert_eq!(names(&t.ok(&alice, "list_folder", json!({"folder": copied_drafts})).await["items"]), ["draft.txt"]);
    assert_eq!(t.used(alice.space).await, used_before + 8 + 5, "copies are charged (current versions only)");
    assert_eq!(code(&t.no(&alice, "copy", json!({"item": q3, "to": drafts})).await), "invalid");
    let copied_file = t.ok(&alice, "copy", json!({"item": uid(&notes), "to": projects, "name": "notes copy.md"})).await;
    assert_eq!(t.ok(&alice, "download", json!({"file": uid(&copied_file)})).await["text"], json!("# Plan\nship it"));
    t.consistent().await;

    // ───────────── trash, restore, delete for good, purge ─────────────
    let gone = t.ok(&alice, "trash", json!({"item": projects})).await;
    assert_eq!(gone["trashed"], json!(true));
    t.hidden(&bob, "list_folder", json!({"folder": projects})).await;
    t.hidden(&alice, "list_folder", json!({"folder": projects})).await;
    t.hidden(&alice, "download", json!({"file": uid(&copied_file)})).await;
    assert!(!names(&t.ok(&alice, "search", json!({"query": "notes copy"})).await["items"]).contains(&"notes copy.md".to_string()));
    let trash = t.ok(&alice, "list_trash", json!({})).await;
    assert_eq!(names(&trash["items"]), ["Projects"], "only what was trashed itself is listed");
    assert_eq!(code(&t.no(&alice, "trash", json!({"item": alice.root})).await), "invalid");
    assert_eq!(code(&t.no(&alice, "restore", json!({"item": uid(&copied_file)})).await), "not_found", "not trashed itself");
    t.folder(&alice, alice.root, "Projects").await; // the name is free again
    let back = t.ok(&alice, "restore", json!({"item": projects})).await;
    assert_eq!(back["name"], json!("Projects (3)"), "a name taken meanwhile is numbered (\"projects (2)\" exists too)");
    t.ok(&bob, "list_folder", json!({"folder": projects})).await; // shares survive the trash
    // Delete for good: bytes, versions, shares and links go, the quota is refunded.
    let doomed = t.upload(&alice, alice.root, "doomed.bin", &vec![9u8; 5000]).await;
    let doomed_id = uid(&doomed);
    t.ok(&alice, "upload_version", json!({"file": doomed_id, "content_base64": b64(&vec![8u8; 6000])})).await;
    t.ok(&alice, "share", json!({"item": doomed_id, "email": "bob@acme.test"})).await;
    t.ok(&alice, "create_link", json!({"item": doomed_id, "access": "Download"})).await;
    let before = t.used(alice.space).await;
    let objects_of = |f: Uuid| {
        let t = &t;
        async move { t.scalar("select count(*) from file_object where tenant_id = $1 and entity = 'DriveFile' and record_id = $2", Some(f)).await }
    };
    assert_eq!(objects_of(doomed_id).await, 2);
    t.hidden(&alice, "delete_forever", json!({"item": doomed_id})).await; // only from the trash
    t.ok(&alice, "trash", json!({"item": doomed_id})).await;
    assert_eq!(code(&t.no(&bob, "delete_forever", json!({"item": doomed_id})).await), "forbidden", "View cannot delete");
    let del = t.ok(&alice, "delete_forever", json!({"item": doomed_id})).await;
    assert_eq!(del["freed_bytes"], json!(11000));
    assert_eq!(t.used(alice.space).await, before - 11000);
    assert_eq!(objects_of(doomed_id).await, 0, "the stored objects are deleted");
    for table in ["e_drive_file", "e_drive_file_version", "e_drive_share", "e_drive_link"] {
        let col = if table == "e_drive_file" { "id" } else { "file" };
        assert_eq!(t.scalar(&format!("select count(*) from {table} where tenant_id = $1 and {col} = $2"), Some(doomed_id)).await, 0, "{table}");
    }
    // A folder deleted for good takes its whole subtree; upkeep purges what stayed too long.
    let old = t.folder(&alice, alice.root, "Old").await;
    let old_inner = t.folder(&alice, old, "Inner").await;
    let old_file = uid(&t.upload(&alice, old_inner, "old.txt", b"old news").await);
    t.ok(&alice, "trash", json!({"item": old})).await;
    assert_eq!(code(&t.no(&alice, "restore", json!({"item": old_inner})).await), "not_found", "inside the trash, not trashed itself");
    t.exec("update e_drive_folder set trashed_at = now() - interval '31 days' where tenant_id = $1 and id = $2", old).await;
    let before = t.used(alice.space).await;
    ferrum_app_drive::maintenance(&k, tenant).await.expect("upkeep");
    assert_eq!(t.scalar("select count(*) from e_drive_folder where tenant_id = $1 and id = $2", Some(old_inner)).await, 0);
    assert_eq!(objects_of(old_file).await, 0);
    assert_eq!(t.used(alice.space).await, before - 8);
    let purged = t
        .scalar(
            "select count(*) from e_drive_activity where tenant_id = $1 and action = 'Delete' and actor is null and item_name = 'Old' and $2::uuid is null",
            None,
        )
        .await;
    assert_eq!(purged, 1, "the purge is logged as the system's");
    let emptied_file = uid(&t.upload(&alice, alice.root, "scratch.txt", b"scratch").await);
    t.ok(&alice, "trash", json!({"item": emptied_file})).await;
    let emptied = t.ok(&alice, "empty_trash", json!({"root": alice.root})).await;
    assert_eq!(emptied["deleted"], json!(1));
    t.consistent().await;

    {
        // ───────────── S7-D5: legal holds, retention policies, ownership transfer ─────────────
        // a_held_file_is_not_purged_and_the_trash_moves_on
        let case = t.folder(&alice, alice.root, "Case 12").await;
        let held_file = uid(&t.upload(&alice, case, "evidence.txt", b"keep me").await);
        let loose = uid(&t.upload(&alice, alice.root, "loose.txt", b"free to go").await);
        let hold = k.place_legal_hold(&admin, None, Some(("DriveFile", held_file)), "case 12").await.expect("a legal hold on a file");
        t.ok(&alice, "trash", json!({"item": held_file})).await; // trash, rename and the rest go on under a hold
        t.ok(&alice, "trash", json!({"item": loose})).await;
        let e = t.no(&alice, "delete_forever", json!({"item": held_file})).await;
        assert!(code(&e) == "conflict" && e.to_string().contains("legal hold"), "{e}");
        let (held_count, held_bytes) =
            (t.scalar("select count(*) from e_drive_file where tenant_id = $1 and id = $2", Some(held_file)).await, t.used(alice.space).await);
        assert_eq!(held_count, 1);
        let emptied = t.ok(&alice, "empty_trash", json!({"root": alice.root})).await;
        assert_eq!((emptied["deleted"].as_i64(), emptied["stayed"].as_i64()), (Some(1), Some(1)), "{emptied}");
        assert_eq!(
            t.scalar("select count(*) from e_drive_file where tenant_id = $1 and id = $2", Some(held_file)).await,
            1,
            "the held file stays in the trash"
        );
        assert_eq!(t.used(alice.space).await, held_bytes - 10, "only what went is refunded");
        // The purge in upkeep does not stall on it: more than a run's batch of lapsed files are purged around the held one.
        t.exec("update e_drive_file set trashed_at = now() - interval '40 days' where tenant_id = $1 and id = $2", held_file).await;
        for i in 0..52 {
            let f = uid(&t.upload(&alice, alice.root, &format!("lapse-{i}.txt"), b"x").await);
            t.ok(&alice, "trash", json!({"item": f})).await;
        }
        t.exec(
            "update e_drive_file set trashed_at = now() - interval '31 days' where tenant_id = $1 and trashed and name like 'lapse-%' and id <> $2",
            held_file,
        )
        .await;
        ferrum_app_drive::maintenance(&k, tenant).await.expect("upkeep");
        // One run purges a whole batch (50) of what may go: the held file, the oldest in the trash, takes none of its places.
        assert_eq!(
            t.scalar("select count(*) from e_drive_file where tenant_id = $1 and name like 'lapse-%' and $2::uuid is null", None).await,
            2,
            "a full batch went in one run, around the held file"
        );
        ferrum_app_drive::maintenance(&k, tenant).await.expect("upkeep again");
        assert_eq!(
            t.scalar("select count(*) from e_drive_file where tenant_id = $1 and name like 'lapse-%' and $2::uuid is null", None).await,
            0,
            "the held file does not take a place in the batch"
        );
        assert_eq!(t.scalar("select count(*) from e_drive_file where tenant_id = $1 and id = $2", Some(held_file)).await, 1, "and it is still there");
        // a_hold_on_a_folder_covers_its_files, and one on a file inside stops its folder
        let case13 = t.folder(&alice, alice.root, "Case 13").await;
        t.upload(&alice, case13, "inside.txt", b"inside").await;
        let folder_hold = k.place_legal_hold(&admin, None, Some(("DriveFolder", case13)), "case 13").await.expect("a hold on a folder");
        t.ok(&alice, "trash", json!({"item": case13})).await;
        let e = t.no(&alice, "delete_forever", json!({"item": case13})).await;
        assert!(code(&e) == "conflict" && e.to_string().contains("legal hold"), "{e}");
        let case14 = t.folder(&alice, alice.root, "Case 14").await;
        let exhibit = uid(&t.upload(&alice, case14, "exhibit.txt", b"exhibit").await);
        let exhibit_hold = k.place_legal_hold(&admin, None, Some(("DriveFile", exhibit)), "case 14").await.expect("a hold on a file in a folder");
        let facts = t.ok(&alice, "item_info", json!({"item": exhibit})).await;
        assert_eq!(facts["custody"]["held"], json!(true), "the details say it is held: {facts}");
        t.ok(&alice, "trash", json!({"item": case14})).await;
        let e = t.no(&alice, "delete_forever", json!({"item": case14})).await;
        assert!(code(&e) == "conflict" && e.to_string().contains("holds items under a legal hold"), "{e}");
        let sweep = t.ok(&alice, "empty_trash", json!({"root": alice.root})).await;
        assert_eq!(sweep["deleted"], json!(0), "nothing under a hold goes: {sweep}");
        // Released, they go.
        k.release_legal_hold(&admin, exhibit_hold).await.expect("release");
        t.ok(&alice, "delete_forever", json!({"item": case14})).await;
        k.release_legal_hold(&admin, folder_hold).await.expect("release");
        k.release_legal_hold(&admin, hold).await.expect("release");
        t.ok(&alice, "delete_forever", json!({"item": case13})).await;
        t.ok(&alice, "delete_forever", json!({"item": held_file})).await;
        // prune_keeps_versions_of_held_and_retained_files (the workspace keeps 3)
        let ledger = uid(&t.upload(&alice, alice.root, "ledger.txt", b"v1").await);
        let ledger_hold = k.place_legal_hold(&admin, None, Some(("DriveFile", ledger)), "ledger").await.expect("hold");
        for i in 2..=6 {
            t.ok(&alice, "upload_version", json!({"file": ledger, "text": format!("v{i}")})).await;
        }
        let versions_of = "select count(*) from e_drive_file_version where tenant_id = $1 and file = $2";
        assert_eq!(t.scalar(versions_of, Some(ledger)).await, 6, "no version of a held file is pruned");
        k.release_legal_hold(&admin, ledger_hold).await.expect("release");
        t.ok(&alice, "upload_version", json!({"file": ledger, "text": "v7"})).await;
        assert_eq!(t.scalar(versions_of, Some(ledger)).await, 3, "released: the workspace's limit applies again");
        // keep_days_refuses_delete_forever_until_passed; a policy needs a number
        let vault = t.folder(&alice, alice.root, "Contracts").await;
        let e = k
            .insert(&admin, "DriveRetention", obj(json!({"policy_name": "Nothing", "keep_days": 0, "trash_after_days": 0, "reason": "none"})))
            .await
            .expect_err("a policy with no days");
        assert_eq!(code(&e), "validation_failed");
        k.insert(
            &admin,
            "DriveRetention",
            obj(json!({"policy_name": "Contracts", "folder": vault, "keep_days": 30, "trash_after_days": 0, "reason": "Contract law"})),
        )
        .await
        .expect("a policy");
        let signed = uid(&t.upload(&alice, vault, "signed.txt", b"v1").await);
        for i in 2..=5 {
            t.ok(&alice, "upload_version", json!({"file": signed, "text": format!("v{i}")})).await;
        }
        assert_eq!(t.scalar(versions_of, Some(signed)).await, 5, "within the minimum no version is removed");
        t.ok(&alice, "trash", json!({"item": signed})).await;
        let e = t.no(&alice, "delete_forever", json!({"item": signed})).await;
        assert!(code(&e) == "conflict" && e.to_string().contains("kept until") && e.to_string().contains("Contracts"), "{e}");
        t.exec("update e_drive_file_version set created_at = now() - interval '31 days' where tenant_id = $1 and file = $2", signed).await;
        t.exec("update e_drive_file set created_at = now() - interval '31 days' where tenant_id = $1 and id = $2", signed).await;
        t.ok(&alice, "delete_forever", json!({"item": signed})).await;
        // retention_trashes_untouched_files_but_not_held_ones
        let shelf = t.folder(&alice, alice.root, "Shelf").await;
        k.insert(&admin, "DriveRetention", obj(json!({"policy_name": "Shelf", "folder": shelf, "keep_days": 0, "trash_after_days": 10, "reason": "Tidy up"})))
            .await
            .expect("a policy");
        let (stale, stale_held, fresh) = (
            uid(&t.upload(&alice, shelf, "stale.txt", b"s").await),
            uid(&t.upload(&alice, shelf, "stale-held.txt", b"h").await),
            uid(&t.upload(&alice, shelf, "fresh.txt", b"f").await),
        );
        let shelf_hold = k.place_legal_hold(&admin, None, Some(("DriveFile", stale_held)), "shelf").await.expect("hold");
        for f in [stale, stale_held] {
            t.exec("update e_drive_file set modified_at = now() - interval '11 days' where tenant_id = $1 and id = $2", f).await;
        }
        ferrum_app_drive::maintenance(&k, tenant).await.expect("upkeep");
        let trashed = |f: Uuid| {
            let t = &t;
            async move { t.scalar("select count(*) from e_drive_file where tenant_id = $1 and id = $2 and trashed", Some(f)).await }
        };
        assert_eq!(
            (trashed(stale).await, trashed(stale_held).await, trashed(fresh).await),
            (1, 0, 0),
            "untouched files go to the trash, held and fresh ones do not"
        );
        k.release_legal_hold(&admin, shelf_hold).await.expect("release");
        // transfer_moves_quota_and_keeps_edit_access
        let gift = uid(&t.upload(&alice, alice.root, "gift.txt", &vec![7u8; 5000]).await);
        let (a0, b0) = (t.used(alice.space).await, t.used(bob.space).await);
        let given = t.ok(&alice, "transfer_ownership", json!({"item": gift, "to": "bob@acme.test"})).await;
        assert_eq!((given["name"].as_str(), given["permission"].as_str()), (Some("gift.txt"), Some("Edit")), "{given}");
        assert_eq!((t.used(alice.space).await, t.used(bob.space).await), (a0 - 5000, b0 + 5000), "the bytes change payer");
        assert_eq!(t.scalar("select count(*) from e_drive_file where tenant_id = $1 and id = $2 and owner = 'bob@acme.test' and root = (select root_folder from e_drive_space where owner = 'bob@acme.test')", Some(gift)).await, 1);
        assert_eq!(t.ok(&bob, "item_info", json!({"item": gift})).await["permission"], json!("Manage"), "the new owner manages it");
        t.ok(&alice, "upload_version", json!({"file": gift, "text": "still mine to edit"})).await;
        assert_eq!(code(&t.no(&alice, "transfer_ownership", json!({"item": gift, "to": "frank@acme.test"})).await), "forbidden", "no longer hers to give");
        // transfer_repeat_returns_the_same
        let shares = "select count(*) from e_drive_share where tenant_id = $1 and file = $2";
        let again = t.ok(&alice, "transfer_ownership", json!({"item": gift, "to": "bob@acme.test"})).await;
        assert_eq!(uid(&again), gift);
        assert_eq!(t.scalar(shares, Some(gift)).await, 1, "no second share");
        assert_eq!(
            t.scalar("select count(*) from e_drive_activity where tenant_id = $1 and file = $2 and action = 'Transfer'", Some(gift)).await,
            1,
            "one transfer logged"
        );
        // transfer_refused_in_team_folders_and_while_being_edited; to someone who is not in the workspace
        let team = uid(
            &t.ok(&erin, "create_team_folder", json!({"name": "Hold Team", "members": [{"member": "alice@acme.test", "role": "Manager"}]})).await["folder"],
        );
        let teamfile = uid(&t.upload(&alice, team, "team.txt", b"team").await);
        let e = t.no(&alice, "transfer_ownership", json!({"item": teamfile, "to": "bob@acme.test"})).await;
        assert!(e.to_string().contains("belong to the team"), "{e}");
        let busy = uid(&t.upload(&alice, alice.root, "busy.txt", b"busy").await);
        t.exec(
            "insert into drive_wopi_lock (tenant_id, file, lock, expires_at, holder) values ($1, $2, 'x', now() + interval '10 minutes', 'carol@acme.test')",
            busy,
        )
        .await;
        let e = t.no(&alice, "transfer_ownership", json!({"item": busy, "to": "bob@acme.test"})).await;
        assert!(code(&e) == "conflict" && e.to_string().contains("open for editing by carol@acme.test"), "{e}");
        t.exec("delete from drive_wopi_lock where tenant_id = $1 and file = $2", busy).await;
        assert_eq!(code(&t.no(&alice, "transfer_ownership", json!({"item": busy, "to": "nobody@acme.test"})).await), "validation_failed");
        t.hidden(&frank, "transfer_ownership", json!({"item": busy, "to": "frank@acme.test"})).await;
        t.ok(&alice, "share", json!({"item": busy, "email": "bob@acme.test", "permission": "Manage"})).await;
        assert_eq!(
            code(&t.no(&bob, "transfer_ownership", json!({"item": busy, "to": "bob@acme.test"})).await),
            "forbidden",
            "not the owner, not an administrator"
        );
        t.ok(&erin, "transfer_ownership", json!({"item": busy, "to": "frank@acme.test", "keep_access": "None"})).await;
        t.hidden(&alice, "transfer_ownership", json!({"item": busy, "to": "alice@acme.test"})).await;
        t.consistent().await;
    }

    {
        // ───────────── S7-D2: what Drive makes of files (text, made in the job itself: no helper needed) ─────────────
        let object_of = |file: Uuid| {
            let k = k.clone();
            async move {
                let mut tx = k.db.tenant_tx(tenant).await.unwrap();
                let o: String = sqlx::query_scalar(
                "select v.stored_file from e_drive_file f join e_drive_file_version v on v.tenant_id = f.tenant_id and v.id = f.current_version where f.tenant_id = $1 and f.id = $2",
            )
            .bind(tenant)
            .bind(file)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
                tx.commit().await.unwrap();
                o.parse::<Uuid>().unwrap()
            }
        };
        let drain = || {
            let k = k.clone();
            async move { while k.run_jobs_once(8).await.unwrap() > 0 {} }
        };
        let rows = "select count(*) from drive_derivative where tenant_id = $1 and source = $2 and kind = 'text'";
        let words = uid(&t.ok(&alice, "upload", json!({"name": "plan-words.txt", "text": "the quarterly zebra budget is approved"})).await);
        let words_object = object_of(words).await;
        assert_eq!(t.scalar(rows, Some(words_object)).await, 1, "a stored version asks for its text in the same transaction");
        assert_eq!(
            t.scalar("select count(*) from drive_derivative where tenant_id = $1 and source = $2 and kind = 'thumbnail'", Some(words_object)).await,
            0,
            "no thumbnail for text"
        );
        // search_finds_a_file_by_its_words_only_for_who_may_see_it
        assert!(!t.ok(&alice, "search", json!({"query": "zebra"})).await["items"].as_array().unwrap().iter().any(|i| uid(i) == words), "not yet made");
        drain().await;
        assert_eq!(
            t.scalar("select count(*) from drive_derivative where tenant_id = $1 and source = $2 and kind = 'text' and state = 'done'", Some(words_object))
                .await,
            1
        );
        let found = t.ok(&alice, "search", json!({"query": "zebra"})).await;
        let hit = found["items"].as_array().unwrap().iter().find(|i| uid(i) == words).expect("found by its words").clone();
        assert!(hit["snippet"].as_str().unwrap().contains("«zebra»"), "{hit}");
        assert!(!t.ok(&bob, "search", json!({"query": "zebra"})).await["items"].as_array().unwrap().iter().any(|i| uid(i) == words), "not bob's to find");
        // a_person_cannot_ask_for_a_file_they_cannot_download
        let ask = |who: &U, source: Uuid, kind: &str| {
            let (k, ctx, kind) = (k.clone(), who.ctx.clone(), kind.to_string());
            async move { k.insert(&ctx, "DriveDerivativeRequest", obj(json!({"source": source, "kind": kind}))).await }
        };
        assert_eq!(code(&ask(&bob, words_object, "text").await.expect_err("bob may not read the file")), "not_found");
        // a_request_on_a_done_derivative_is_done_at_once_with_its_event; derive_once_for_two_requests
        let first = ask(&alice, words_object, "text").await.expect("a request");
        let (first_id, second_id) = (uid(&Value::Object(first)), uid(&Value::Object(ask(&alice, words_object, "text").await.expect("another"))));
        let state = |id: Uuid| {
            let (k, ctx) = (k.clone(), alice.ctx.clone());
            async move { k.get(&ctx, "DriveDerivativeRequest", id, false).await.unwrap()["state"].clone() }
        };
        assert_eq!((state(first_id).await, state(second_id).await), (json!("Done"), json!("Done")), "done at once: the derivative was there");
        assert_eq!(t.scalar(rows, Some(words_object)).await, 1, "one result for both asks");
        assert_eq!(
            t.scalar("select count(*) from outbox where tenant_id = $1 and topic = 'drive.derivative_ready' and record_id = $2", Some(first_id)).await,
            1,
            "told once"
        );
        let result = k.run_action(&alice.ctx, "DriveDerivativeRequest", first_id, "result", json!({})).await.expect("result");
        assert!(result["text"].as_str().unwrap().contains("quarterly zebra budget"), "{result}");
        // a_person_asks_what_is_not_made_from_the_file: a text file has no thumbnail
        assert_eq!(code(&ask(&alice, words_object, "thumbnail").await.expect_err("a text file has no thumbnail")), "validation_failed");
        t.ok(&alice, "share", json!({"item": words, "email": "bob@acme.test", "permission": "View"})).await;
        assert!(t.ok(&bob, "search", json!({"query": "zebra"})).await["items"].as_array().unwrap().iter().any(|i| uid(i) == words), "shared: found");
        assert!(ask(&bob, words_object, "text").await.is_ok(), "and he may ask");
        // a_new_version_gets_its_own_text
        t.ok(&alice, "upload_version", json!({"file": words, "text": "now it says giraffe"})).await;
        let newer = object_of(words).await;
        assert_ne!(newer, words_object);
        assert_eq!(t.scalar(rows, Some(newer)).await, 1);
        drain().await;
        assert!(t.ok(&alice, "search", json!({"query": "giraffe"})).await["items"].as_array().unwrap().iter().any(|i| uid(i) == words), "the new words");
        assert!(
            !t.ok(&alice, "search", json!({"query": "zebra"})).await["items"].as_array().unwrap().iter().any(|i| uid(i) == words),
            "the old words no longer"
        );
        // rerun_is_refused_while_running; stuck_running_is_requeued
        let derivative = |source: Uuid| format!("select id from drive_derivative where tenant_id = $1 and source = '{source}' and kind = 'text'");
        let d_id: Uuid = {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let id: Uuid = sqlx::query_scalar(sqlx::AssertSqlSafe(derivative(newer))).bind(tenant).fetch_one(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            id
        };
        let req = uid(&Value::Object(ask(&alice, newer, "text").await.expect("a request on the new version")));
        t.exec("update drive_derivative set state = 'running' where tenant_id = $1 and id = $2", d_id).await;
        assert_eq!(code(&k.run_action(&erin.ctx, "DriveDerivativeRequest", req, "rerun", json!({})).await.expect_err("while running")), "conflict");
        assert_eq!(code(&k.run_action(&alice.ctx, "DriveDerivativeRequest", req, "rerun", json!({})).await.expect_err("only an administrator")), "forbidden");
        t.exec("update drive_derivative set created_at = now() - interval '1 hour' where tenant_id = $1 and id = $2", d_id).await;
        ferrum_app_drive::maintenance(&k, tenant).await.expect("upkeep");
        assert_eq!(
            t.scalar("select count(*) from drive_derivative where tenant_id = $1 and id = $2 and state = 'queued'", Some(d_id)).await,
            1,
            "a run with no job is queued again"
        );
        drain().await;
        k.run_action(&erin.ctx, "DriveDerivativeRequest", req, "rerun", json!({})).await.expect("rerun once done");
        assert_eq!(t.scalar("select count(*) from drive_derivative where tenant_id = $1 and id = $2 and state = 'queued'", Some(d_id)).await, 1);
        drain().await;
        // an_undelivered_request_is_delivered_by_upkeep
        t.exec("update e_drive_derivative_request set state = 'Queued', created_at = now() - interval '5 minutes' where tenant_id = $1 and id = $2", req).await;
        ferrum_app_drive::maintenance(&k, tenant).await.expect("upkeep");
        assert_eq!(state(req).await, json!("Done"), "upkeep tells a request whose derivative is done");
        // backfill_reaches_files_made_before
        t.exec("delete from drive_derivative where tenant_id = $1 and source = $2", newer).await;
        ferrum_app_drive::maintenance(&k, tenant).await.expect("upkeep");
        assert_eq!(t.scalar(rows, Some(newer)).await, 1, "a file with no result gets one from upkeep");
        // a_derivative_whose_source_went_keeps_nothing
        t.ok(&alice, "trash", json!({"item": words})).await;
        t.ok(&alice, "delete_forever", json!({"item": words})).await;
        assert_eq!(t.scalar("select count(*) from drive_derivative where tenant_id = $1 and source = $2", Some(newer)).await, 0, "gone with its file");
        {
            // an_infected_file_gives_nothing_of_itself_to_any_reader: bytes, preview, pictures, thumbnail flag, words and
            // an app's result are absent for its owner and for whoever it is shared with, and each refusal says why.
            let sick = uid(&t.ok(&alice, "upload", json!({"name": "okapi-survey.txt", "text": "the okapi survey counts forty animals"})).await);
            let sick_object = object_of(sick).await;
            let other_object = object_of(uid(&t.ok(&alice, "upload", json!({"name": "other.txt", "text": "nothing here"})).await)).await;
            t.exec("update file_object set file_name = 'okapi-thumb-stand-in.txt' where tenant_id = $1 and id = $2", other_object).await;
            t.ok(&alice, "share", json!({"item": sick, "email": "bob@acme.test", "permission": "View"})).await;
            drain().await;
            let asked = uid(&Value::Object(ask(&alice, sick_object, "text").await.expect("a request while clean")));
            // A thumbnail made while it was clean (its result another clean file).
            t.exec(
                "insert into drive_derivative (tenant_id, id, source, kind, spec_digest, tool, state, result_file) \
                 values ($1, gen_random_uuid(), $2, 'thumbnail', repeat('a', 64), 1, 'done', \
                 (select id from file_object where tenant_id = $1 and file_name = 'okapi-thumb-stand-in.txt'))",
                sick_object,
            )
            .await;
            let flagged = |u: &U| {
                let (t, u) = (&t, u.clone());
                async move { t.ok(&u, "search", json!({"query": "forty"})).await["items"].as_array().unwrap().iter().find(|i| uid(i) == sick).cloned() }
            };
            for u in [&alice, &bob] {
                let hit = flagged(u).await.unwrap_or_else(|| panic!("{} finds it while clean", u.email));
                assert_eq!(hit["thumbnail"], json!(true), "{hit}");
                assert!(t.ok(u, "download", json!({"file": sick})).await.is_object());
            }
            assert!(k.run_action(&alice.ctx, "DriveDerivativeRequest", asked, "result", json!({})).await.unwrap()["text"].as_str().unwrap().contains("okapi"));
            t.exec("update file_object set scan_status = 'infected', scan_finding = 'Eicar-Test-Signature' where tenant_id = $1 and id = $2", sick_object)
                .await;
            for u in [&alice, &bob] {
                let e = t.no(u, "download", json!({"file": sick})).await;
                assert_eq!(code(&e), "quarantined", "{}: {e:?}", u.email);
                assert!(e.to_string().contains("Eicar-Test-Signature") && e.to_string().contains("held back"), "the refusal says why: {e}");
                for route in ["thumbnail", "preview", "image/w256-h256-contain-png"] {
                    let e = t.site(Some(&u.ctx), "GET", &format!("/files/{sick}/{route}"), &[], &[], vec![]).await.expect_err("nothing made of it is served");
                    assert_eq!(code(&e), "quarantined", "{} {route}: {e:?}", u.email);
                }
                assert!(flagged(u).await.is_none(), "{}: its words find it no more", u.email);
                let listed = t.ok(u, "search", json!({"query": "okapi"})).await;
                let by_name = listed["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|i| uid(i) == sick)
                    .expect("still found by its name (\"okapi\" is in its name and its words)")
                    .clone();
                assert!(by_name.get("thumbnail").is_none() && by_name.get("snippet").is_none(), "no thumbnail, no words: {by_name}");
                assert_eq!(t.ok(u, "item_info", json!({"item": sick})).await["scan"], json!("infected"), "the page knows to show the banner");
            }
            let result = k.run_action(&alice.ctx, "DriveDerivativeRequest", asked, "result", json!({})).await.expect("result");
            assert!(result["text"].is_null() && result["file"].is_null(), "an app gets nothing of it: {result}");
            assert_eq!(result["note"], json!("the file is held back by the malware scanner"));
            let e = ask(&alice, sick_object, "text").await.expect_err("no new request");
            assert!(e.to_string().contains("held back by the malware scanner"), "{e}");
        }
        t.consistent().await;
    }

    // ───────────── S7-D4: WebDAV (every call through Drive's site as the person, path `dav/...`) ─────────────
    {
        let dav = |who: &U, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]| {
            let (t, ctx, method, path, body) = (&t, who.ctx.clone(), method.to_string(), path.to_string(), body.to_vec());
            let headers: Vec<(String, String)> = headers.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
            async move {
                let h: Vec<(&str, &str)> = headers.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
                t.site(Some(&ctx), &method, &path, &[], &h, body).await
            }
        };
        // A listing names collections by their addresses (percent-encoded, as clients read them): spaces read back as spaces.
        let body = |r: &ferrum_kernel::SiteResponse| String::from_utf8_lossy(&r.body).replace("%20", " ");
        let file_id = |name: &'static str, owner: &'static str| {
            let k = k.clone();
            async move {
                let mut tx = k.db.tenant_tx(tenant).await.unwrap();
                let id: Uuid = sqlx::query_scalar("select id from e_drive_file where tenant_id = $1 and name = $2 and owner = $3 and not trashed")
                    .bind(tenant)
                    .bind(name)
                    .bind(owner)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                id
            }
        };
        let lock_body: &[u8] =
            b"<?xml version=\"1.0\"?><D:lockinfo xmlns:D=\"DAV:\"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>";
        // propfind_lists_only_what_the_person_sees
        let shared_dir = t.folder(&alice, alice.root, "Dav Shared").await;
        let private_dir = t.folder(&alice, alice.root, "Dav Private Names").await;
        t.ok(&alice, "share", json!({"item": shared_dir, "email": "bob@acme.test", "permission": "Edit"})).await;
        let top = dav(&bob, "PROPFIND", "/dav/", &[("depth", "1")], b"").await.expect("the top");
        let listing = body(&top);
        assert!(["My Drive", "Team folders", "Shared with me"].iter().all(|n| listing.contains(n)), "{listing}");
        let shared = dav(&bob, "PROPFIND", "/dav/Shared with me", &[("depth", "1")], b"").await.expect("shared with me");
        let listing = body(&shared);
        assert!(listing.contains("Dav Shared") && !listing.contains("Dav Private Names"), "only what was shared: {listing}");
        let _ = private_dir;
        // depth_infinity_is_refused
        let refused = dav(&bob, "PROPFIND", "/dav/", &[("depth", "infinity")], b"").await.expect("answered");
        assert_eq!(refused.status, 403);
        assert!(body(&refused).contains("propfind-finite-depth"));
        // put_new_and_put_version, get_streams_with_ranges_and_etag
        let made = dav(&bob, "PUT", "/dav/My Drive/a.txt", &[], b"first words").await.expect("a new file");
        assert!(made.status == 201 || made.status == 204, "{}", made.status);
        dav(&bob, "PUT", "/dav/My%20Drive/a.txt", &[], b"second words").await.expect("a new version");
        let a = file_id("a.txt", "bob@acme.test").await;
        assert_eq!(t.scalar("select version_no::bigint from e_drive_file where tenant_id = $1 and id = $2", Some(a)).await, 2, "one file, two versions");
        let got = dav(&bob, "GET", "/dav/My Drive/a.txt", &[], b"").await.expect("the file");
        assert_eq!(body(&got), "second words");
        let etag = header(&got, "etag").expect("an ETag").to_string();
        assert!(etag.starts_with('"') && etag.len() == 66, "the quoted sha256: {etag}");
        assert_eq!(dav(&bob, "GET", "/dav/My Drive/a.txt", &[("if-none-match", &etag)], b"").await.expect("not modified").status, 304);
        // put_past_quota_is_507
        k.update(&erin.ctx, "DriveSpace", bob.space, obj(json!({"quota_mb": 1})), None).await.expect("a small quota");
        let big = dav(&bob, "PUT", "/dav/My Drive/big.bin", &[], &vec![7u8; 1_100_000]).await.expect("answered");
        assert_eq!(big.status, 507, "past the quota");
        assert_eq!(t.scalar("select count(*) from e_drive_file where tenant_id = $1 and name = 'big.bin' and $2::uuid is null", None).await, 0, "no file row");
        k.update(&erin.ctx, "DriveSpace", bob.space, obj(json!({"quota_mb": 5120})), None).await.expect("the quota back");
        // delete_goes_to_the_trash, also when the item is under a legal hold
        dav(&bob, "PUT", "/dav/My Drive/held.txt", &[], b"evidence").await.expect("put");
        let held = file_id("held.txt", "bob@acme.test").await;
        let hold = k.place_legal_hold(&admin, None, Some(("DriveFile", held)), "dav").await.expect("a hold");
        dav(&bob, "DELETE", "/dav/My Drive/held.txt", &[], b"").await.expect("deleted");
        assert_eq!(t.scalar("select count(*) from e_drive_file where tenant_id = $1 and id = $2 and trashed", Some(held)).await, 1, "trashed, not purged");
        let trash = t.ok(&bob, "list_trash", json!({})).await;
        assert!(trash["items"].as_array().unwrap().iter().any(|i| uid(i) == held), "recoverable from the trash");
        k.release_legal_hold(&admin, hold).await.expect("release");
        // move_across_spaces_needs_manage
        dav(&alice, "PUT", "/dav/My Drive/Dav Shared/m.txt", &[], b"to move").await.expect("alice puts");
        let denied =
            dav(&bob, "MOVE", "/dav/Shared with me/Dav Shared/m.txt", &[("destination", "/api/dav/drive/My Drive/m.txt")], b"").await.expect("answered");
        assert_eq!(denied.status, 403, "Edit is not Manage across spaces");
        let moved = dav(&alice, "MOVE", "/dav/My Drive/Dav Shared/m.txt", &[("destination", "/api/dav/drive/My Drive/m.txt")], b"").await.expect("answered");
        assert_eq!(moved.status, 201, "the owner may");
        // lock_excludes_the_online_editor_and_back; expired_lock_is_ignored
        t.ok(&bob, "share", json!({"item": a, "email": "alice@acme.test", "permission": "Edit"})).await;
        let locked = dav(&bob, "LOCK", "/dav/My Drive/a.txt", &[("timeout", "Second-600")], lock_body).await.expect("a lock");
        assert_eq!(locked.status, 200, "{}", body(&locked));
        assert_eq!(
            t.scalar("select count(*) from drive_wopi_lock where tenant_id = $1 and file = $2 and lock like 'dav:%'", Some(a)).await,
            1,
            "one row for every way of editing"
        );
        let e = t.no(&alice, "upload_version", json!({"file": a, "text": "while locked"})).await;
        assert!(e.to_string().contains("WebDAV client"), "the editors wait and say why: {e}");
        t.exec("update drive_wopi_lock set expires_at = now() - interval '1 minute' where tenant_id = $1 and file = $2", a).await;
        t.ok(&alice, "upload_version", json!({"file": a, "text": "after the lock lapsed"})).await;
        // ... and the reverse: an editor's lock refuses a LOCK
        t.exec("insert into drive_wopi_lock (tenant_id, file, lock, expires_at, holder) values ($1, $2, 'browser:x', now() + interval '10 minutes', 'alice@acme.test') on conflict (tenant_id, file) do update set lock = excluded.lock, expires_at = excluded.expires_at, holder = excluded.holder", a).await;
        assert_eq!(dav(&bob, "LOCK", "/dav/My Drive/a.txt", &[], lock_body).await.expect("answered").status, 423);
        t.exec("delete from drive_wopi_lock where tenant_id = $1 and file = $2", a).await;
        // lock_on_unmapped_name_creates_an_empty_file
        let made = dav(&bob, "LOCK", "/dav/My Drive/new-from-lock.docx", &[], lock_body).await.expect("a lock on a free name");
        // RFC 4918 9.10.4: a lock on an unmapped address creates the resource and answers 201 Created.
        assert_eq!(made.status, 201, "{}", body(&made));
        let fresh = file_id("new-from-lock.docx", "bob@acme.test").await;
        assert_eq!(t.scalar("select size::bigint from e_drive_file where tenant_id = $1 and id = $2", Some(fresh)).await, 0, "an empty file");
        // a_view_only_person_cannot_put
        let theirs = uid(&t.ok(&alice, "upload", json!({"name": "view-only.txt", "text": "mine"})).await);
        t.ok(&alice, "share", json!({"item": theirs, "email": "bob@acme.test", "permission": "View"})).await;
        let refused = dav(&bob, "PUT", "/dav/Shared with me/view-only.txt", &[], b"overwritten").await.expect("answered");
        assert_eq!(refused.status, 403);
        assert_eq!(t.scalar("select version_no::bigint from e_drive_file where tenant_id = $1 and id = $2", Some(theirs)).await, 1, "version count unchanged");
        // mkcol, and the names the systems make are refused
        assert!(matches!(dav(&bob, "MKCOL", "/dav/My Drive/Dav Dir", &[], b"").await.map(|r| r.status), Ok(201)));
        assert!(dav(&bob, "PUT", "/dav/My Drive/.DS_Store", &[], b"x").await.map(|r| r.status >= 400).unwrap_or(true), "the systems' own files are refused");
        t.consistent().await;
    }

    // ───────────── public links ─────────────
    let link = t.ok(&alice, "create_link", json!({"item": report_id})).await;
    let token = link["token"].as_str().unwrap().to_string();
    assert_eq!(link["url"], json!(format!("/api/site/acme/drive/links/{token}")));
    assert_eq!(link["page"], json!(format!("/drive/s/acme/{token}")), "the page people open");
    let stored: (String, i64) = {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let row = sqlx::query_as(
            "select token_hash, (select count(*) from e_drive_link l where l.tenant_id = $1 and to_jsonb(l)::text like '%' || $3 || '%') \
                                  from e_drive_link where tenant_id = $1 and id = $2",
        )
        .bind(tenant)
        .bind(uid(&link))
        .bind(&token)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        row
    };
    assert_eq!(stored.0, hex::encode(<sha2::Sha256 as sha2::Digest>::digest(token.as_bytes())), "only the token's hash is stored");
    assert_eq!(stored.1, 0, "the token itself is stored nowhere");
    let tok = |s: &str| format!("/links/{s}");
    let view = t.json(t.site(None, "GET", &tok(&token), &[], &[], vec![]).await.unwrap());
    assert_eq!((view["item"]["name"].as_str(), view["link"]["access"].as_str()), (Some("report.pdf"), Some("View")));
    assert!(view["item"].get("owner").is_none() && view["item"].get("permission").is_none(), "guests see no people");
    let preview = t.site(None, "GET", &format!("{}/content", tok(&token)), &[("inline", "1")], &[], vec![]).await.unwrap();
    assert_eq!((preview.content_type.as_str(), preview.body.len()), ("image/png", 1200));
    let refused = t.site(None, "GET", &format!("{}/content", tok(&token)), &[], &[], vec![]).await.expect_err("a View link does not download");
    let unknown = t.site(None, "GET", &tok(&"A".repeat(43)), &[], &[], vec![]).await.expect_err("unknown token");
    let malformed = t.site(None, "GET", &tok("not-a-token"), &[], &[], vec![]).await.expect_err("malformed token");
    assert_eq!((refused.to_string(), code(&refused)), (unknown.to_string(), code(&unknown)));
    assert_eq!(malformed.to_string(), unknown.to_string());
    // A signed-in customer (a site session, S4-P4) is served exactly as anyone: the link's token is the right, not the session. The
    // page answers the same with and without one: the item, its preview, the refusal of a download a View link does not give, an unknown token.
    let (_, customer) = t.person("customer@acme.test", &[]).await;
    let seen = t.json(t.site(Some(&customer), "GET", &tok(&token), &[], &[], vec![]).await.expect("a signed-in customer opens the link"));
    assert_eq!(seen, view, "the page answers the same with and without a session");
    let seen_preview = t.site(Some(&customer), "GET", &format!("{}/content", tok(&token)), &[("inline", "1")], &[], vec![]).await.expect("preview");
    assert_eq!((seen_preview.content_type.as_str(), seen_preview.body.len()), ("image/png", 1200));
    let refused_signed =
        t.site(Some(&customer), "GET", &format!("{}/content", tok(&token)), &[], &[], vec![]).await.expect_err("a View link does not download");
    let unknown_signed = t.site(Some(&customer), "GET", &tok(&"A".repeat(43)), &[], &[], vec![]).await.expect_err("unknown token");
    assert_eq!((refused_signed.to_string(), code(&refused_signed)), (refused.to_string(), code(&refused)));
    assert_eq!((unknown_signed.to_string(), code(&unknown_signed)), (unknown.to_string(), code(&unknown)));
    // The session is no right of its own: what is not a link's page is still a Drive user's alone, and a customer has no space.
    assert!(t.site(Some(&customer), "GET", "/space", &[], &[], vec![]).await.is_err(), "a customer without Drive has no space");
    // A guest: someone outside the workspace gets a link for them alone, by mail. Sharing with them
    // again replaces it; they can only be Viewers.
    let shared = t.ok(&alice, "share", json!({"item": report_id, "email": "Pat@Partner.test", "permission": "View"})).await;
    assert_eq!((shared["guest"].clone(), shared["mailed"].clone(), shared["email"].clone()), (json!(true), json!(true), json!("pat@partner.test")));
    let pats_mail = || async {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let content: String =
            sqlx::query_scalar("select content from e_communication where tenant_id = $1 and recipients = 'pat@partner.test' order by created_at desc limit 1")
                .bind(tenant)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        content
    };
    let mail = pats_mail().await;
    let page =
        |mail: &str| mail.split("https://erp.acme.test/drive/s/acme/").nth(1).map(|rest| rest[..43].to_string()).unwrap_or_else(|| panic!("a link in {mail}"));
    let pats = page(&mail);
    assert!(mail.contains("shared &quot;report.pdf&quot; with you"), "{mail}");
    let seen = t.json(t.site(None, "GET", &tok(&pats), &[], &[], vec![]).await.unwrap());
    assert_eq!((seen["item"]["name"].as_str(), seen["link"]["access"].as_str()), (Some("report.pdf"), Some("Download")));
    let listed = t.ok(&alice, "list_links", json!({"item": report_id})).await;
    assert!(listed["links"].as_array().unwrap().iter().any(|l| l["email"] == json!("pat@partner.test") && l["active"] == json!(true)), "{listed}");
    t.ok(&alice, "share", json!({"item": report_id, "email": "pat@partner.test"})).await;
    t.site(None, "GET", &tok(&pats), &[], &[], vec![]).await.expect_err("the first link stops when a new one is sent");
    assert!(t.site(None, "GET", &tok(&page(&pats_mail().await)), &[], &[], vec![]).await.is_ok());
    let editor = t.no(&alice, "share", json!({"item": report_id, "email": "pat@partner.test", "permission": "Edit"})).await;
    assert!(matches!(editor, Error::Validation(_)), "{editor:?}");

    // A link carries a note for whoever opens it, and list_links says what the workspace asks of the next one.
    let noted = t.ok(&alice, "create_link", json!({"item": report_id, "note": "  For the audit  "})).await;
    assert_eq!(noted["note"], json!("For the audit"));
    let seen = t.json(t.site(None, "GET", &tok(noted["token"].as_str().unwrap()), &[], &[], vec![]).await.unwrap());
    assert_eq!(seen["link"]["note"], json!("For the audit"));
    assert!(view["link"]["note"].is_null(), "a link made without one has none");
    let listed = t.ok(&alice, "list_links", json!({"item": report_id})).await;
    assert!(listed["links"].as_array().unwrap().iter().any(|l| l["note"] == json!("For the audit")), "{listed}");
    assert_eq!(listed["policy"], json!({"allow_public_links": true, "max_link_days": 0, "link_password_required": false}));
    assert_eq!(code(&t.no(&alice, "create_link", json!({"item": report_id, "note": "x".repeat(281)})).await), "validation_failed");
    t.ok(&alice, "revoke_link", json!({"link": uid(&noted)})).await;

    // A download cap holds under concurrency.
    let capped = t.ok(&alice, "create_link", json!({"item": uid(&notes), "access": "Download", "max_downloads": 3})).await;
    let capped_token = capped["token"].as_str().unwrap().to_string();
    let site = k.hooks.site("drive").unwrap().clone();
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let (k, site, path) = (k.clone(), site.clone(), format!("/links/{capped_token}/content"));
        tasks.push(tokio::spawn(async move { site.handle(&k, request(tenant, None, "GET", &path, &[], &[], vec![])).await }));
    }
    let mut served = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(r) => {
                // The guest's download names the stored version, which the server streams.
                assert!(r.body.is_empty() && r.headers.iter().any(|(h, _)| h == ferrum_kernel::hooks::STREAM_FILE_HEADER));
                served += 1;
            }
            Err(e) => assert_eq!(e.to_string(), unknown.to_string()),
        }
    }
    assert_eq!(served, 3, "exactly max_downloads deliveries");
    let links = t.ok(&alice, "list_links", json!({"item": uid(&notes)})).await;
    assert_eq!((links["links"][0]["download_count"].as_i64(), links["links"][0]["active"].as_bool()), (Some(3), Some(false)));
    assert_eq!(t.site(None, "GET", &tok(&capped_token), &[], &[], vec![]).await.expect_err("used up").to_string(), unknown.to_string());
    let public_log = t
        .scalar("select count(*) from e_drive_activity where tenant_id = $1 and file = $2 and action = 'Public Download' and actor is null", Some(uid(&notes)))
        .await;
    assert_eq!(public_log, 3);
    // Passwords: a grant per unlock, ten wrong guesses lock the link.
    let locked = t.ok(&alice, "create_link", json!({"item": secret, "access": "Download", "password": "open sesame"})).await;
    let lt = locked["token"].as_str().unwrap().to_string();
    assert_eq!(code(&t.site(None, "GET", &tok(&lt), &[], &[], vec![]).await.expect_err("no password")), "unauthorized");
    let unlock = |pw: &str| {
        let (t, lt) = (&t, lt.clone());
        let body = serde_json::to_vec(&json!({"password": pw})).unwrap();
        async move { t.site(None, "POST", &format!("/links/{lt}/unlock"), &[], &[], body).await }
    };
    for _ in 0..10 {
        assert_eq!(code(&unlock("guess").await.expect_err("wrong")), "unauthorized");
    }
    assert_eq!(code(&unlock("open sesame").await.expect_err("locked")), "too_many_requests", "even the right password waits out the lock");
    t.exec("update e_drive_link set locked_until = now() - interval '1 second' where tenant_id = $1 and id = $2", uid(&locked)).await;
    let grant = t.json(unlock("open sesame").await.unwrap())["grant"].as_str().unwrap().to_string();
    let inside = t.json(t.site(None, "GET", &tok(&lt), &[], &[("x-drive-grant", &grant)], vec![]).await.unwrap());
    assert_eq!(names(&inside["items"]), ["salary.xlsx"]);
    let got = t.site(None, "GET", &format!("/links/{lt}/content"), &[("file", &salary.to_string()), ("grant", &grant)], &[], vec![]).await.unwrap();
    assert_eq!(got.body, b"PK\x03\x04 salaries");
    assert!(header(&got, "content-disposition").unwrap().starts_with("attachment; filename=\"salary.xlsx\""));
    let (exp, sig) = grant.split_once('.').unwrap();
    let forged = format!("{}.{sig}", exp.parse::<i64>().unwrap() + 3600);
    assert_eq!(code(&t.site(None, "GET", &tok(&lt), &[], &[("x-drive-grant", &forged)], vec![]).await.expect_err("forged grant")), "unauthorized");
    // Nothing outside the shared folder is reachable through it.
    let e = t.site(None, "GET", &format!("/links/{lt}/content"), &[("file", &plan.to_string()), ("grant", &grant)], &[], vec![]).await.expect_err("outside");
    assert_eq!(e.to_string(), unknown.to_string());
    let e = t.site(None, "GET", &tok(&lt), &[("folder", &alice.root.to_string())], &[("x-drive-grant", &grant)], vec![]).await.expect_err("above the share");
    assert_eq!(e.to_string(), unknown.to_string());
    // Expiry, trash and revocation all close a link — and look like an unknown token.
    let dated = t.ok(&alice, "create_link", json!({"item": report_id, "expires_at": "2099-01-01"})).await;
    let dt = dated["token"].as_str().unwrap().to_string();
    t.site(None, "GET", &tok(&dt), &[], &[], vec![]).await.unwrap();
    t.exec("update e_drive_link set expires_at = now() - interval '1 second' where tenant_id = $1 and id = $2", uid(&dated)).await;
    assert_eq!(t.site(None, "GET", &tok(&dt), &[], &[], vec![]).await.expect_err("expired").to_string(), unknown.to_string());
    t.ok(&alice, "trash", json!({"item": report_id})).await;
    assert_eq!(t.site(None, "GET", &tok(&token), &[], &[], vec![]).await.expect_err("trashed").to_string(), unknown.to_string());
    t.ok(&alice, "restore", json!({"item": report_id})).await;
    t.site(None, "GET", &tok(&token), &[], &[], vec![]).await.unwrap();
    assert_eq!(code(&t.no(&bob, "revoke_link", json!({"link": uid(&link)})).await), "not_found", "bob cannot see the file");
    t.ok(&alice, "revoke_link", json!({"link": uid(&link)})).await;
    assert_eq!(t.site(None, "GET", &tok(&token), &[], &[], vec![]).await.expect_err("revoked").to_string(), unknown.to_string());
    // Workspace policy.
    k.update(
        &admin,
        "DriveSettings",
        ferrum_domain::util::id(&t.k.list(&admin, "DriveSettings", &ListQuery::default()).await.unwrap().rows[0], "id").unwrap(),
        obj(json!({"max_link_days": 7, "link_password_required": true})),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        t.ok(&alice, "list_links", json!({"item": secret})).await["policy"],
        json!({"allow_public_links": true, "max_link_days": 7, "link_password_required": true}),
        "the dialog shows the rules before they fail"
    );
    assert_eq!(code(&t.no(&alice, "create_link", json!({"item": secret, "password": "long enough"})).await), "validation_failed", "must expire within 7 days");
    assert_eq!(
        code(&t.no(&alice, "create_link", json!({"item": secret, "expires_at": (chrono::Utc::now() + chrono::Duration::days(3)).to_rfc3339()})).await),
        "validation_failed"
    );
    t.ok(
        &alice,
        "create_link",
        json!({"item": secret, "password": "long enough", "expires_at": (chrono::Utc::now() + chrono::Duration::days(3)).to_rfc3339()}),
    )
    .await;
    let settings_id = ferrum_domain::util::id(&t.k.list(&admin, "DriveSettings", &ListQuery::default()).await.unwrap().rows[0], "id").unwrap();
    k.update(&admin, "DriveSettings", settings_id, obj(json!({"allow_public_links": false})), None).await.unwrap();
    assert_eq!(code(&t.no(&alice, "create_link", json!({"item": secret})).await), "forbidden");
    assert_eq!(t.site(None, "GET", &tok(&lt), &[], &[("x-drive-grant", &grant)], vec![]).await.expect_err("links off").to_string(), unknown.to_string());
    k.update(&admin, "DriveSettings", settings_id, obj(json!({"allow_public_links": true, "max_link_days": 0, "link_password_required": false})), None)
        .await
        .unwrap();

    // ───────────── quotas hold under concurrent uploads ─────────────
    let gina = t.user("gina@acme.test", &["Drive User"]).await;
    k.update(&erin.ctx, "DriveSpace", gina.space, obj(json!({"quota_mb": 1})), None).await.expect("an administrator sets a quota");
    let mut folders = Vec::new();
    for i in 0..10 {
        folders.push(t.folder(&gina, gina.root, &format!("f{i}")).await);
    }
    let mut tasks = Vec::new();
    for f in folders {
        let (k, site, ctx) = (k.clone(), site.clone(), gina.ctx.clone());
        let fs = f.to_string();
        tasks.push(tokio::spawn(async move {
            site.handle(&k, request(tenant, Some(&ctx), "POST", "/upload", &[("name", "chunk.bin"), ("folder", &fs)], &[], vec![1u8; 300 * 1024])).await
        }));
    }
    let mut ok = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(r) => {
                assert_eq!(r.status, 201);
                ok += 1;
            }
            Err(e) => assert!(e.to_string().contains("storage quota exceeded"), "{e}"),
        }
    }
    assert_eq!(ok, 3, "three 300 KB files fit in 1 MB, a fourth does not");
    assert_eq!(t.used(gina.space).await, 3 * 300 * 1024);
    assert_eq!(t.ok(&gina, "usage", json!({})).await["space"]["quota_bytes"], json!(1 << 20));
    t.consistent().await;

    // ───────────── search filters, recent, starred, comments ─────────────
    let today = alice.ctx.today().format("%Y-%m-%d").to_string();
    let yesterday = (alice.ctx.today() - chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
    let texts = t.ok(&alice, "search", json!({"type": "Text", "modified_from": today})).await;
    assert!(names(&texts["items"]).contains(&"notes.md".to_string()));
    assert_eq!(t.ok(&alice, "search", json!({"type": "Text", "modified_to": yesterday})).await["items"], json!([]));
    let teams = t.ok(&bob, "search", json!({"type": "folder", "query": "engin"})).await;
    assert_eq!(names(&teams["items"]), ["Engineering"]);
    let pdfs = t.ok(&erin, "search", json!({"owner": "alice@acme.test", "type": "PDF", "sort": "name"})).await;
    assert_eq!(names(&pdfs["items"]), ["report (2).pdf", "REPORT (3).PDF"], "by owner and type (report.pdf holds a PNG)");
    assert_eq!(t.ok(&erin, "search", json!({"owner": "bob@acme.test", "type": "PDF"})).await["items"], json!([]));
    assert_eq!(code(&t.no(&alice, "search", json!({})).await), "validation_failed");
    assert_eq!(code(&t.no(&alice, "search", json!({"type": "Spaceship"})).await), "validation_failed");
    // The bar's search (`shell.search`) asks for the same, as results that open them.
    let bar = |u: &U, q: &'static str| {
        let (t, ctx) = (&t, u.ctx.clone());
        async move { t.json(t.site(Some(&ctx), "GET", "/find", &[("q", q)], &[], vec![]).await.expect("find")) }
    };
    let found = bar(&bob, "engin").await;
    let team = found["results"].as_array().unwrap().iter().find(|r| r["title"] == json!("Engineering")).expect("a team folder, found by name");
    assert_eq!((team["icon"].as_str(), team["url"].as_str().unwrap().starts_with("/open/DriveFolder/")), (Some("folder"), true));
    assert!(team["subtitle"].as_str().unwrap().starts_with("Team folder"), "{team}");
    let found = bar(&alice, "report").await;
    let pdf = found["results"].as_array().unwrap().iter().find(|r| r["title"] == json!("report (2).pdf")).expect("a file, found by name");
    assert_eq!((pdf["icon"].as_str(), pdf["url"].as_str().unwrap().starts_with("/open/DriveFile/")), (Some("file-text"), true));
    assert!(!bar(&alice, "salary").await["results"].as_array().unwrap().is_empty(), "alice's own");
    assert!(bar(&bob, "salary").await["results"].as_array().unwrap().is_empty(), "only what bob may open");
    let short = t.site(Some(&alice.ctx), "GET", "/find", &[("q", "r")], &[], vec![]).await.expect_err("the bar asks with two characters or more");
    assert_eq!(code(&short), "validation_failed");
    let recent = names(&t.ok(&alice, "recent", json!({})).await["items"]);
    assert!(recent.contains(&"notes.md".to_string()), "{recent:?}");
    t.ok(&alice, "star", json!({"item": uid(&notes)})).await;
    t.ok(&alice, "star", json!({"item": uid(&notes)})).await; // idempotent
    assert_eq!(names(&t.ok(&alice, "starred", json!({})).await["items"]), ["notes.md"]);
    t.ok(&alice, "unstar", json!({"item": uid(&notes)})).await;
    assert_eq!(t.ok(&alice, "starred", json!({})).await["items"], json!([]));
    let mine = t.ok(&carol, "add_comment", json!({"file": uid(&spec), "body": "Mine to delete"})).await;
    t.ok(&carol, "delete_comment", json!({"comment": uid(&mine)})).await;
    assert_eq!(code(&t.no(&frank, "delete_comment", json!({"comment": uid(&c)})).await), "not_found");
    let info = t.ok(&alice, "item_info", json!({"item": uid(&spec)})).await;
    assert_eq!((info["comments"].as_i64(), info["path"].as_str()), (Some(1), Some("Engineering")));

    // ───────────── reports for administrators ─────────────
    let by_user = ferrum_domain::reports::run(&k, &erin.ctx, "drive_storage_by_user", &none).await.expect("by user");
    let alice_row = by_user["rows"].as_array().unwrap().iter().find(|r| r["owner"] == json!("alice@acme.test")).unwrap().clone();
    let alice_used = t.used(alice.space).await;
    assert_eq!(alice_row["used_mb"], json!(format!("{:.1}", alice_used as f64 / 1_048_576.0)));
    let by_team = ferrum_domain::reports::run(&k, &erin.ctx, "drive_storage_by_team", &none).await.expect("by team");
    assert_eq!(by_team["rows"][0]["team"], json!("Engineering"));
    assert_eq!(by_team["rows"][0]["members"], json!(3));
    let by_type = ferrum_domain::reports::run(&k, &erin.ctx, "drive_storage_by_type", &none).await.expect("by type");
    let files_total: i64 = t.scalar("select count(*) from e_drive_file where tenant_id = $1 and $2::uuid is null", None).await;
    assert_eq!(by_type["totals"]["files"], json!(files_total));
    let largest = ferrum_domain::reports::run(&k, &erin.ctx, "drive_largest_files", &HashMap::from([("limit".to_string(), "50".to_string())])).await.unwrap();
    assert_eq!(largest["rows"][0]["name"], json!("spec.txt"));
    assert_eq!(largest["rows"][0]["owner"], json!("Engineering"));
    let public = ferrum_domain::reports::run(&k, &erin.ctx, "drive_shared_externally", &none).await.unwrap();
    let active: Vec<(&str, Option<&str>)> = public["rows"].as_array().unwrap().iter().map(|r| (r["item"].as_str().unwrap(), r["sent_to"].as_str())).collect();
    assert_eq!(
        active,
        [("Secret", None), ("Secret", None), ("report.pdf", Some("pat@partner.test"))],
        "the capped, expired and revoked links are not active; the two Secret links and the one sent to Pat are"
    );
    t.consistent().await;

    // ── online editing over WOPI (src/office.rs) ──
    let err = t.site(Some(&alice.ctx), "POST", "/editor/00000000-0000-0000-0000-000000000000", &[], &[], vec![]).await.unwrap_err();
    assert!(err.to_string().contains("not set up"), "{err}");
    let editor = fake_editor().await;
    // SAFETY: the scenario is this binary's only test; nothing else reads the environment now.
    unsafe {
        std::env::set_var("FERRUM_OFFICE_URL", &editor);
        std::env::set_var("FERRUM_OFFICE_WOPI_URL", "http://ferrum.test/");
        std::env::remove_var("FERRUM_OFFICE_IPS");
    }
    let doc = uid(&t.upload(&alice, alice.root, "plan.docx", b"PK first version").await);
    let opened = t.json(t.site(Some(&alice.ctx), "POST", &format!("/editor/{doc}"), &[], &[], vec![]).await.unwrap());
    assert_eq!(opened["action"], json!("edit"));
    let url = opened["url"].as_str().unwrap();
    // Collabora's close and version history buttons, which post to the web app (C2).
    assert!(
        url.starts_with("http://office.test/browser/x/cool.html?closebutton=1&revisionhistory=1&WOPISrc=http%3A%2F%2Fferrum.test%2Fapi%2Fsite%2Facme%2Fdrive%2Fwopi%2Ffiles%2F"),
        "{url}"
    );
    assert!(url.ends_with(&doc.to_string()), "{url}");
    let token = opened["access_token"].as_str().unwrap().to_string();
    assert!(opened["access_token_ttl"].as_i64().unwrap() > chrono::Utc::now().timestamp_millis());

    let wopi = |file: Uuid, tail: &'static str, method: &'static str, token: String, headers: Vec<(&'static str, String)>, body: Vec<u8>| {
        let t = &t;
        async move {
            let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            t.site(None, method, &format!("/wopi/files/{file}{tail}"), &[("access_token", token.as_str())], &headers, body).await.unwrap()
        }
    };
    let info = wopi(doc, "", "GET", token.clone(), vec![], vec![]).await;
    assert_eq!(info.status, 200);
    let signed_info =
        t.site(Some(&alice.ctx), "GET", &format!("/wopi/files/{doc}"), &[("access_token", token.as_str())], &[], vec![]).await.expect("wopi with a session");
    assert_eq!(signed_info.body, info.body, "the editor server's call answers the same with a session: its token is the right");
    let info = t.json(info);
    assert_eq!((info["BaseFileName"].clone(), info["Size"].clone(), info["UserCanWrite"].clone()), (json!("plan.docx"), json!(16), json!(true)));
    assert_eq!(info["SupportsLocks"], json!(true));
    // The editor talks to the web app (C2): who is in it, and its buttons that open Drive's panels.
    assert_eq!(
        (info["PostMessageOrigin"].clone(), info["EnableShare"].clone(), info["FileVersionPostMessage"].clone(), info["ClosePostMessage"].clone()),
        (json!("https://erp.acme.test"), json!(false), json!(true), json!(true)),
        "Drive's own header holds Share: the editor's is hidden (0.16.0)"
    );
    assert_eq!(info["UserExtraInfo"]["mail"], json!("alice@acme.test"));
    let got = wopi(doc, "/contents", "GET", token.clone(), vec![], vec![]).await;
    assert_eq!((got.status, got.body.as_slice()), (200, &b"PK first version"[..]));
    assert_eq!(header(&got, "X-WOPI-ItemVersion"), Some("1"));

    let put = |lock: Option<&str>, body: &'static [u8]| {
        let mut h = vec![("x-wopi-override", "PUT".to_string())];
        if let Some(l) = lock {
            h.push(("x-wopi-lock", l.to_string()));
        }
        wopi(doc, "/contents", "POST", token.clone(), h, body.to_vec())
    };
    let op = |name: &'static str, lock: &'static str| {
        wopi(doc, "", "POST", token.clone(), vec![("x-wopi-override", name.into()), ("x-wopi-lock", lock.into())], vec![])
    };
    assert_eq!(put(None, b"PK no lock").await.status, 409, "a file with content is saved under a lock");
    assert_eq!(op("LOCK", "L1").await.status, 200);
    let taken = op("LOCK", "L2").await;
    assert_eq!((taken.status, header(&taken, "X-WOPI-Lock")), (409, Some("L1")));
    assert_eq!(header(&op("GET_LOCK", "").await, "X-WOPI-Lock"), Some("L1"));
    assert_eq!(put(Some("L2"), b"PK wrong lock").await.status, 409);
    let saved = put(Some("L1"), b"PK second version").await;
    assert_eq!((saved.status, header(&saved, "X-WOPI-ItemVersion")), (200, Some("2")));
    let versions = t.ok(&alice, "list_versions", json!({"file": doc})).await;
    assert_eq!(versions["versions"].as_array().map(Vec::len), Some(2), "{versions}");
    assert_eq!(wopi(doc, "/contents", "GET", token.clone(), vec![], vec![]).await.body, b"PK second version");
    assert_eq!(op("REFRESH_LOCK", "L1").await.status, 200);
    assert_eq!(op("UNLOCK", "L2").await.status, 409);
    assert_eq!(op("UNLOCK", "L1").await.status, 200);
    assert_eq!(header(&op("GET_LOCK", "").await, "X-WOPI-Lock"), Some(""));

    // Tokens: only genuine, for this file, workspace and person.
    let other = uid(&t.upload(&alice, alice.root, "other.docx", b"PK other").await);
    assert_eq!(wopi(other, "", "GET", token.clone(), vec![], vec![]).await.status, 401, "another file");
    let forged = format!("{}x", &token[..token.len() - 1]);
    assert_eq!(wopi(doc, "", "GET", forged, vec![], vec![]).await.status, 401);
    assert_eq!(wopi(doc, "", "GET", String::new(), vec![], vec![]).await.status, 401);

    // Bob sees nothing of Alice's until she shares; then he may read but not save or lock.
    let hidden = t.site(Some(&bob.ctx), "POST", &format!("/editor/{doc}"), &[], &[], vec![]).await.unwrap_err();
    assert_eq!(hidden.to_string(), "Drive item not found");
    t.ok(&alice, "share", json!({"item": doc, "email": "bob@acme.test", "permission": "View"})).await;
    let bobs = t.json(t.site(Some(&bob.ctx), "POST", &format!("/editor/{doc}"), &[], &[], vec![]).await.unwrap());
    let bob_token = bobs["access_token"].as_str().unwrap().to_string();
    let bob_info = t.json(wopi(doc, "", "GET", bob_token.clone(), vec![], vec![]).await);
    assert_eq!(bob_info["UserCanWrite"], json!(false));
    assert_eq!((bob_info["EnableShare"].clone(), bob_info["FileSharingPostMessage"].clone()), (json!(false), json!(false)), "only managers share");
    let bob_lock = wopi(doc, "", "POST", bob_token.clone(), vec![("x-wopi-override", "LOCK".into()), ("x-wopi-lock", "B".into())], vec![]).await;
    assert_eq!(bob_lock.status, 404, "no edit right: answered like a missing file");

    // A blank spreadsheet, filled by its first save without a lock (it is empty).
    let blank = t.json(t.site(Some(&alice.ctx), "POST", "/new", &[("kind", "xlsx"), ("folder", &alice.root.to_string())], &[], vec![]).await.unwrap());
    assert_eq!(blank["name"], json!("Untitled.xlsx"));
    let sheet = uid(&blank);
    let sheet_token =
        t.json(t.site(Some(&alice.ctx), "POST", &format!("/editor/{sheet}"), &[], &[], vec![]).await.unwrap())["access_token"].as_str().unwrap().to_string();
    let first = wopi(sheet, "/contents", "POST", sheet_token, vec![("x-wopi-override", "PUT".into())], b"PK sheet".to_vec()).await;
    assert_eq!(first.status, 200);
    let bad_kind = t.site(Some(&alice.ctx), "POST", "/new", &[("kind", "exe")], &[], vec![]).await.unwrap_err();
    assert!(bad_kind.to_string().contains("kind must be"), "{bad_kind}");

    // Save As, Save a copy and Export as (MS-WOPI PutRelativeFile): the editor writes a new file beside the open one, for
    // whoever may add files to its folder. (Tested against this stand-in editor, not a real one.)
    let relative = |file: Uuid, token: &str, headers: &[(&'static str, &str)], body: &'static [u8]| {
        let mut h = vec![("x-wopi-override", "PUT_RELATIVE".to_string())];
        h.extend(headers.iter().map(|(k, v)| (*k, v.to_string())));
        wopi(file, "", "POST", token.to_string(), h, body.to_vec())
    };
    let versions_of = |file: Uuid| {
        let t = &t;
        async move { t.scalar("select count(*) from e_drive_file_version where tenant_id = $1 and file = $2", Some(file)).await }
    };
    let can_save_as = |token: String| {
        let t = &t;
        let info = wopi(doc, "", "GET", token, vec![], vec![]);
        async move { t.json(info.await)["UserCanNotWriteRelative"].clone() }
    };
    assert_eq!(can_save_as(token.clone()).await, json!(false), "alice may add files beside it");
    // save_as_makes_a_file_beside_it, the_copy_is_counted_in_the_quota
    let used = t.used(alice.space).await;
    let r = relative(doc, &token, &[("x-wopi-suggestedtarget", ".docx")], b"PK a copy").await;
    assert_eq!(r.status, 200);
    let saved = t.json(r);
    assert_eq!(saved["Name"], json!("plan (2).docx"), "a suggested name is the open file's, numbered");
    let url = saved["Url"].as_str().unwrap().to_string();
    let (at, copy_token) = url.split_once("?access_token=").unwrap_or_else(|| panic!("a token in {url}"));
    let copy: Uuid = at.rsplit('/').next().unwrap().parse().unwrap();
    assert_eq!(at, format!("http://ferrum.test/api/site/acme/drive/wopi/files/{copy}"));
    assert_eq!(
        (saved["HostEditUrl"].clone(), saved["HostViewUrl"].clone()),
        (json!(format!("https://erp.acme.test/drive/item/{copy}")), saved["HostEditUrl"].clone())
    );
    assert_eq!(t.ok(&alice, "item_info", json!({"item": copy})).await["parent"], json!(alice.root));
    assert_eq!(t.ok(&alice, "download", json!({"file": copy})).await["content_base64"], json!(b64(b"PK a copy")));
    assert_eq!(wopi(copy, "", "GET", copy_token.to_string(), vec![], vec![]).await.status, 200);
    assert_eq!(wopi(doc, "", "GET", copy_token.to_string(), vec![], vec![]).await.status, 401, "its token opens the copy alone");
    assert_eq!(t.used(alice.space).await, used + 9, "the copy is charged to the folder's payer");
    // save_as_takes_a_name_in_utf7
    let r = relative(doc, &token, &[("x-wopi-suggestedtarget", "R+AOk-sum+AOk-.docx")], b"PK cv").await;
    assert_eq!((r.status, t.json(r)["Name"].clone()), (200, json!("R\u{e9}sum\u{e9}.docx")));
    // save_as_with_a_fixed_name_does_not_overwrite, unless asked to
    let before = versions_of(doc).await;
    assert_eq!(relative(doc, &token, &[("x-wopi-relativetarget", "plan.docx")], b"PK over").await.status, 409);
    assert_eq!(versions_of(doc).await, before, "a name the editor may not change, taken: nothing is written");
    let r = relative(doc, &token, &[("x-wopi-relativetarget", "other.docx"), ("x-wopi-overwriterelativetarget", "true")], b"PK over").await;
    assert_eq!((r.status, t.json(r)["Name"].clone()), (200, json!("other.docx")));
    assert_eq!(versions_of(other).await, 2, "asked to, it is one more version of that file");
    // save_as_with_both_names_is_501, save_as_with_a_bad_name_is_400
    assert_eq!(relative(doc, &token, &[("x-wopi-suggestedtarget", ".docx"), ("x-wopi-relativetarget", "x.docx")], b"PK").await.status, 501);
    for bad in [&[("x-wopi-relativetarget", "a/b.docx")][..], &[("x-wopi-suggestedtarget", "+AOl-.docx")], &[]] {
        assert_eq!(relative(doc, &token, bad, b"PK").await.status, 400, "{bad:?}");
    }
    // save_as_is_refused_without_edit_on_the_folder: Bob views the file and nothing of Alice's folder.
    assert_eq!(can_save_as(bob_token.clone()).await, json!(true));
    let files = || {
        let t = &t;
        async move { t.scalar("select count(*) from e_drive_file where tenant_id = $1 and $2::uuid is null", None).await }
    };
    let count = files().await;
    assert_eq!(relative(doc, &bob_token, &[("x-wopi-suggestedtarget", ".docx")], b"PK bob's").await.status, 404);
    assert_eq!(files().await, count, "and no file");

    // Only from the editor's addresses, when the operator lists them.
    unsafe { std::env::set_var("FERRUM_OFFICE_IPS", "10.9.9.9") };
    assert_eq!(wopi(doc, "", "GET", token.clone(), vec![], vec![]).await.status, 403);
    unsafe { std::env::remove_var("FERRUM_OFFICE_IPS") };
    t.consistent().await;

    // ── keys in the vault (src/keys.rs) ──
    // What Drive signs names the version of the key it came from, and no other key opens it. What names no version is
    // refused like anything else malformed.
    let kept_wopi = token.clone();
    let plain = t.ok(&alice, "create_link", json!({"item": doc})).await["token"].as_str().unwrap().to_string();
    assert!(token.starts_with(&format!("{}.", alice.id)) && token.split('.').nth(2) == Some("v1"), "{token}");
    assert!(grant.split('.').nth(1) == Some("v1"), "{grant}");
    assert_eq!(wopi(doc, "", "GET", token.replacen(".v1.", ".", 1), vec![], vec![]).await.status, 401, "a token without its version");
    let unversioned = grant.replacen(".v1.", ".", 1);
    let refused = t.site(None, "GET", &tok(&lt), &[], &[("x-drive-grant", &unversioned)], vec![]).await.expect_err("a grant without its version");
    assert_eq!(code(&refused), "unauthorized");
    // A new version of Drive's key signs from then on, and what the version before signed keeps working until it expires.
    assert_eq!(k.rotate_owner_key(ferrum_kernel::vault::Scope::Workspace(tenant), "drive").await.expect("a new version"), 2);
    let opened = t.json(t.site(Some(&alice.ctx), "POST", &format!("/editor/{doc}"), &[], &[], vec![]).await.expect("an editor session"));
    let fresh = opened["access_token"].as_str().unwrap().to_string();
    assert_eq!(fresh.split('.').nth(2), Some("v2"), "{fresh}");
    assert_eq!(wopi(doc, "", "GET", fresh, vec![], vec![]).await.status, 200);
    assert_eq!(wopi(doc, "", "GET", token.clone(), vec![], vec![]).await.status, 200, "signed before the new version");
    let new_grant = t.json(unlock("open sesame").await.expect("a grant"))["grant"].as_str().unwrap().to_string();
    assert_eq!(new_grant.split('.').nth(1), Some("v2"), "{new_grant}");
    for g in [&grant, &new_grant] {
        t.site(None, "GET", &tok(&lt), &[], &[("x-drive-grant", g)], vec![]).await.expect("a grant from either version opens the link");
    }
    // A sandbox of this workspace (made as the platform makes one: a copy under another id, marked) has keys of its own:
    // the live workspace's tokens do not open the copy.
    let copy = k
        .create_tenant(NewTenant {
            slug: "acme-try".into(),
            name: "Acme (sandbox)".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["drive".into(), "comms".into()],
            settings: None,
        })
        .await
        .expect("a workspace for the copy");
    {
        let mut tx = k.db.system_tx().await.unwrap();
        for sql in [
            "alter table tenant disable trigger tenant_sandbox_kept",
            "update tenant set sandbox_of = $1, sandbox_from = 'here', sandbox_until = current_date + 30 where id = $2",
            "alter table tenant enable trigger tenant_sandbox_kept",
        ] {
            sqlx::query(sql).bind(tenant).bind(copy).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
    }
    let site = k.hooks.site("drive").unwrap().clone();
    let r = site.handle(&k, request(copy, None, "GET", &format!("/wopi/files/{doc}"), &[("access_token", &token)], &[], vec![])).await.unwrap();
    assert_eq!(r.status, 401, "the live workspace's token opens nothing in the copy");

    // ── browser editors (src/office.rs; Ferrum docs/plan/browser-editors.md) ──
    let budget = uid(&t.upload(&alice, alice.root, "budget.xlsx", b"PK budget 1").await);
    let open = |u: &U, file: Uuid, extra: &'static [(&'static str, &'static str)]| {
        let (t, ctx) = (&t, u.ctx.clone());
        async move {
            let mut q = vec![("kind", "browser")];
            q.extend_from_slice(extra);
            t.site(Some(&ctx), "POST", &format!("/editor/{file}"), &q, &[], vec![]).await.map(|r| t.json(r))
        }
    };
    let open_as = |u: &U, session: &'static str| {
        let (t, ctx) = (&t, u.ctx.clone());
        async move {
            let q = [("kind", "browser"), ("session", session)];
            t.json(t.site(Some(&ctx), "POST", &format!("/editor/{budget}"), &q, &[], vec![]).await.unwrap())
        }
    };
    let save = |u: &U, lock: Option<&str>, base: Option<i64>, body: &'static [u8]| {
        let (t, ctx) = (&t, u.ctx.clone());
        let (lock, base) = (lock.map(str::to_string), base.map(|b| b.to_string()));
        async move {
            let q: Vec<(&str, &str)> = [("lock", lock.as_deref()), ("base", base.as_deref())].into_iter().filter_map(|(k, v)| Some((k, v?))).collect();
            t.site(Some(&ctx), "POST", &format!("/files/{budget}/versions"), &q, &[], body.to_vec()).await.map(|r| t.json(r))
        }
    };
    let lock_op = |u: &U, lock: &str, op: &'static str| {
        let (t, ctx, lock) = (&t, u.ctx.clone(), lock.to_string());
        async move { t.site(Some(&ctx), "POST", &format!("/editor/{budget}/lock"), &[("lock", lock.as_str()), ("op", op)], &[], vec![]).await.map(|r| t.json(r)) }
    };
    let err = open(&alice, budget, &[]).await.unwrap_err();
    assert!(err.to_string().contains("not set up"), "{err}");
    let kinds = || {
        let (t, ctx) = (&t, alice.ctx.clone());
        async move { t.json(t.site(Some(&ctx), "GET", "/editors", &[], &[], vec![]).await.unwrap()) }
    };
    assert_eq!(kinds().await, json!({"online": true, "browser": false}));
    // SAFETY: as above.
    unsafe { std::env::set_var("FERRUM_EDITORS_URL", "https://editors.test/") };
    let a1 = open(&alice, budget, &[]).await.unwrap();
    assert_eq!((a1["kind"].clone(), a1["url"].clone(), a1["action"].clone()), (json!("browser"), json!("https://editors.test/relay.html"), json!("edit")));
    assert_eq!((a1["version"].clone(), a1["size"].clone(), a1["held_by"].clone(), a1["lock_seconds"].clone()), (json!(1), json!(11), Value::Null, json!(1800)));
    assert_eq!((a1["folder"].clone(), kinds().await["browser"].clone()), (json!(alice.root), json!(true)));
    let l1 = a1["lock"].as_str().unwrap().to_string();
    assert!(l1.starts_with("browser:"), "{l1}");

    // While the session is open only its saves count, and only from the version it opened.
    let busy = save(&alice, None, None, b"PK upload").await.unwrap_err();
    assert_eq!(code(&busy), "conflict");
    assert!(busy.to_string().contains("'budget.xlsx' is being edited by alice@acme.test in a browser editor"), "{busy}");
    assert_eq!(save(&alice, Some(&l1), Some(1), b"PK budget 2").await.unwrap()["version"], json!(2));
    let stale = save(&alice, Some(&l1), Some(1), b"PK stale").await.unwrap_err();
    assert!(stale.to_string().contains("changed since it was opened (version 1, now 2)"), "{stale}");
    assert_eq!(code(&t.no(&alice, "restore_version", json!({"file": budget, "version": 1})).await), "conflict");

    // Bob may edit it, but not while Alice does: not here, not in the online editor, not by upload.
    t.ok(&alice, "share", json!({"item": budget, "email": "bob@acme.test", "permission": "Edit"})).await;
    let b1 = open(&bob, budget, &[]).await.unwrap();
    assert_eq!(
        (b1["action"].clone(), b1["held_by"].clone(), b1["held_in"].clone(), b1["lock"].clone()),
        (json!("view"), json!("alice@acme.test"), json!("browser"), Value::Null)
    );
    let bob_wopi =
        t.json(t.site(Some(&bob.ctx), "POST", &format!("/editor/{budget}"), &[], &[], vec![]).await.unwrap())["access_token"].as_str().unwrap().to_string();
    assert_eq!(t.json(wopi(budget, "", "GET", bob_wopi.clone(), vec![], vec![]).await)["UserCanWrite"], json!(false), "the online editor opens it read-only");
    let wopi_lock = wopi(budget, "", "POST", bob_wopi.clone(), vec![("x-wopi-override", "LOCK".into()), ("x-wopi-lock", "W".into())], vec![]).await;
    assert_eq!(wopi_lock.status, 409);
    assert_eq!(code(&save(&bob, None, None, b"PK bob").await.unwrap_err()), "conflict");
    assert_eq!(open(&bob, budget, &[("take_over", "true")]).await.unwrap()["action"], json!("view"), "only Alice may move her session");

    // Alice's second tab opens read-only until it takes her session over; the first tab's lock is then stale.
    assert_eq!(open(&alice, budget, &[]).await.unwrap()["action"], json!("view"));
    let a3 = open(&alice, budget, &[("take_over", "true")]).await.unwrap();
    assert_eq!(a3["action"], json!("edit"));
    let l3 = a3["lock"].as_str().unwrap().to_string();
    assert_ne!(l3, l1);
    assert_eq!(code(&save(&alice, Some(&l1), Some(2), b"PK old tab").await.unwrap_err()), "conflict");

    // The lock is refreshed, taken back after it lapsed if nobody took it, and released.
    assert_eq!(lock_op(&alice, &l3, "refresh").await.unwrap()["lock_seconds"], json!(1800));
    // The page's route runs the operation drive.drive_space.editor_lock; an agent runs it by the same door.
    assert_eq!(t.ok(&alice, "editor_lock", json!({"file": budget, "lock": l3, "op": "refresh"})).await["lock_seconds"], json!(1800));
    assert_eq!(code(&t.no(&frank, "editor_lock", json!({"file": budget, "lock": l3, "op": "refresh"})).await), "not_found", "not frank's file");
    assert_eq!(code(&lock_op(&alice, &l1, "refresh").await.unwrap_err()), "conflict");
    assert!(lock_op(&alice, "nonsense", "refresh").await.is_err());
    assert!(lock_op(&alice, &l3, "explode").await.is_err());
    let lapse = "update drive_wopi_lock set expires_at = now() - interval '1 minute' where tenant_id = $1 and file = $2";
    t.exec(lapse, budget).await;
    assert_eq!(save(&alice, Some(&l3), Some(2), b"PK budget 3").await.unwrap()["version"], json!(3));
    let live = "select count(*) from drive_wopi_lock where tenant_id = $1 and file = $2 and expires_at > now()";
    assert_eq!(t.scalar(live, Some(budget)).await, 1, "the lapsed lock was taken back");
    t.exec(lapse, budget).await;
    let b2 = open(&bob, budget, &[]).await.unwrap();
    assert_eq!(b2["action"], json!("edit"), "a lapsed lock is free");
    let lb = b2["lock"].as_str().unwrap().to_string();
    let late = save(&alice, Some(&l3), Some(3), b"PK late").await.unwrap_err();
    assert!(late.to_string().contains("being edited by bob@acme.test in a browser editor"), "{late}");
    assert_eq!(lock_op(&bob, &lb, "release").await.unwrap()["released"], json!(true));
    assert_eq!(lock_op(&bob, &lb, "release").await.unwrap()["released"], json!(true), "releasing twice is fine");
    assert_eq!(t.scalar(live, Some(budget)).await, 0);

    // The same page launching again (React mounts it twice in development) gets its own lock back;
    // another page of the same person does not.
    let first = open_as(&alice, "0123456789abcdef0123456789abcdef").await;
    let again = open_as(&alice, "0123456789ABCDEF0123456789ABCDEF").await;
    assert_eq!((first["action"].clone(), again["action"].clone()), (json!("edit"), json!("edit")));
    assert_eq!(again["lock"], first["lock"]);
    assert_eq!(open_as(&alice, "fedcba9876543210fedcba9876543210").await["action"], json!("view"));
    assert_eq!(open_as(&alice, "not-hex").await["action"], json!("view"), "a malformed key is a page of its own");
    assert_eq!(lock_op(&alice, first["lock"].as_str().unwrap(), "release").await.unwrap()["released"], json!(true));

    // An online editor session holds the file the same way and says who took it.
    let alice_wopi =
        t.json(t.site(Some(&alice.ctx), "POST", &format!("/editor/{budget}"), &[], &[], vec![]).await.unwrap())["access_token"].as_str().unwrap().to_string();
    let wopi_op =
        |name: &'static str| wopi(budget, "", "POST", alice_wopi.clone(), vec![("x-wopi-override", name.into()), ("x-wopi-lock", "W1".into())], vec![]);
    assert_eq!(wopi_op("LOCK").await.status, 200);
    let b3 = open(&bob, budget, &[]).await.unwrap();
    assert_eq!((b3["action"].clone(), b3["held_by"].clone(), b3["held_in"].clone()), (json!("view"), json!("alice@acme.test"), json!("online")));
    let during = save(&bob, None, None, b"PK during").await.unwrap_err();
    assert!(during.to_string().contains("in the online editor"), "{during}");
    assert_eq!(wopi_op("UNLOCK").await.status, 200);

    // A check-out holds it too; a viewer opens read-only; a stranger sees nothing.
    t.ok(&alice, "check_out", json!({"file": budget})).await;
    let b4 = open(&bob, budget, &[]).await.unwrap();
    assert_eq!((b4["action"].clone(), b4["held_by"].clone(), b4["held_in"].clone()), (json!("view"), json!("alice@acme.test"), json!("checkout")));
    t.ok(&alice, "check_in", json!({"file": budget})).await;
    let viewer = open(&bob, doc, &[]).await.unwrap();
    assert_eq!((viewer["action"].clone(), viewer["held_by"].clone(), viewer["lock"].clone()), (json!("view"), Value::Null, Value::Null));
    assert_eq!(open(&frank, budget, &[]).await.unwrap_err().to_string(), "Drive item not found");
    // two_people_save_one_presentation: Alice and Bob in one deck share the online editor's lock; each save is a version
    // in its saver's name; a browser editor is kept out meanwhile; a session opened to look cannot Save As. (A stand-in
    // editor: what a real one shows is the team lead's walk.)
    let deck = uid(&t.upload(&alice, alice.root, "deck.pptx", b"PK deck 1").await);
    t.ok(&alice, "share", json!({"item": deck, "email": "bob@acme.test", "permission": "Edit"})).await;
    let session = |u: &U, query: &'static [(&'static str, &'static str)]| {
        let (t, ctx) = (&t, u.ctx.clone());
        async move { t.json(t.site(Some(&ctx), "POST", &format!("/editor/{deck}"), query, &[], vec![]).await.expect("an editor session")) }
    };
    let (a, b) = (session(&alice, &[]).await, session(&bob, &[]).await);
    assert_eq!((a["action"].clone(), b["action"].clone()), (json!("edit"), json!("edit")));
    let (at, bt) = (a["access_token"].as_str().unwrap().to_string(), b["access_token"].as_str().unwrap().to_string());
    let deck_op = |token: &str, name: &'static str| {
        wopi(deck, "", "POST", token.to_string(), vec![("x-wopi-override", name.into()), ("x-wopi-lock", "S1".into())], vec![])
    };
    assert_eq!((deck_op(&at, "LOCK").await.status, deck_op(&bt, "LOCK").await.status), (200, 200), "one lock, shared");
    for tk in [&at, &bt] {
        assert_eq!(t.json(wopi(deck, "", "GET", tk.clone(), vec![], vec![]).await)["UserCanWrite"], json!(true));
    }
    let put_deck = |token: &str, body: &'static [u8]| {
        wopi(deck, "/contents", "POST", token.to_string(), vec![("x-wopi-override", "PUT".into()), ("x-wopi-lock", "S1".into())], body.to_vec())
    };
    assert_eq!((put_deck(&at, b"PK deck 2").await.status, put_deck(&bt, b"PK deck 3").await.status), (200, 200));
    let versions = t.ok(&alice, "list_versions", json!({"file": deck})).await;
    let by: Vec<(i64, String)> =
        versions["versions"].as_array().unwrap().iter().map(|v| (v["version"].as_i64().unwrap(), v["author"].as_str().unwrap().to_string())).collect();
    assert_eq!(by[..2], [(3, "bob@acme.test".to_string()), (2, "alice@acme.test".to_string())], "each save in its saver's name");
    let kept_out = open(&bob, deck, &[]).await.unwrap();
    assert_eq!((kept_out["action"].clone(), kept_out["held_in"].clone()), (json!("view"), json!("online")), "no browser editor meanwhile");
    assert_eq!(deck_op(&at, "UNLOCK").await.status, 200);
    let looking = session(&alice, &[("action", "view")]).await;
    assert_eq!(looking["action"], json!("view"));
    let look_token = looking["access_token"].as_str().unwrap().to_string();
    let r = wopi(
        deck,
        "",
        "POST",
        look_token.clone(),
        vec![("x-wopi-override", "PUT_RELATIVE".into()), ("x-wopi-suggestedtarget", ".pptx".into())],
        b"PK".to_vec(),
    )
    .await;
    assert_eq!(r.status, 401, "a session that only looks makes no file");
    assert_eq!(t.json(wopi(deck, "", "GET", look_token, vec![], vec![]).await)["UserCanNotWriteRelative"], json!(true));
    unsafe { std::env::remove_var("FERRUM_EDITORS_URL") };
    t.consistent().await;

    // ── working together (src/collab.rs; Ferrum docs/plan/collaboration.md, C1) ──
    let told = |u: &U, like: &'static str| {
        let (t, id) = (&t, u.id);
        async move { t.scalar(&format!("select count(*) from notification where tenant_id = $1 and user_id = $2 and title like '{like}'"), Some(id)).await }
    };
    let notes = uid(&t.upload(&alice, alice.root, "notes.txt", b"plans").await);
    t.ok(&alice, "share", json!({"item": notes, "email": "bob@acme.test", "permission": "Comment"})).await;

    // A mention tells those who may see the file; the owner hears of comments by others.
    let said =
        t.ok(&bob, "add_comment", json!({"file": notes, "body": "@alice see this, @frank too", "mentions": ["alice@acme.test", "FRANK@acme.test"]})).await;
    assert_eq!(said["mentioned"], json!(["alice@acme.test"]), "frank may not see the file");
    assert_eq!(told(&alice, "% mentioned you on \"notes.txt\"").await, 1);
    assert_eq!(told(&alice, "% commented on \"notes.txt\"").await, 0, "a mention is enough");
    assert_eq!(told(&frank, "% mentioned you on%").await, 0);
    t.ok(&bob, "add_comment", json!({"file": notes, "body": "and one more thing"})).await;
    assert_eq!(told(&alice, "% commented on \"notes.txt\"").await, 1);
    let reply = t.ok(&alice, "add_comment", json!({"file": notes, "body": "thanks @bob", "mentions": "bob@acme.test, alice@acme.test"})).await;
    assert_eq!(reply["mentioned"], json!(["bob@acme.test"]), "nobody is told of their own comment");
    assert_eq!(told(&bob, "% mentioned you on \"notes.txt\"").await, 1);

    // Presence: who has the file open now, for those who may see it.
    let beat = |u: &U, file: Uuid, mode: &'static str| {
        let (t, ctx) = (&t, u.ctx.clone());
        async move { t.site(Some(&ctx), "POST", &format!("/presence/{file}"), &[("mode", mode)], &[], vec![]).await.map(|r| t.json(r)) }
    };
    let who = |u: &U, files: String| {
        let (t, ctx) = (&t, u.ctx.clone());
        async move { t.json(t.site(Some(&ctx), "GET", "/presence", &[("files", files.as_str())], &[], vec![]).await.unwrap()) }
    };
    assert_eq!(beat(&alice, notes, "edit").await.unwrap()["present"], json!([]));
    assert_eq!(beat(&bob, notes, "view").await.unwrap()["present"], json!([{"name": "alice", "mode": "edit"}]));
    assert_eq!(beat(&alice, notes, "edit").await.unwrap()["present"], json!([{"name": "bob", "mode": "view"}]));
    assert_eq!(who(&bob, format!("{notes},{doc}")).await["present"], json!({notes.to_string(): [{"name": "alice", "mode": "edit"}]}));
    assert_eq!(who(&frank, notes.to_string()).await["present"], json!({}), "a file frank may not see");
    assert_eq!(beat(&frank, notes, "view").await.unwrap_err().to_string(), "Drive item not found");
    assert!(beat(&alice, notes, "dance").await.is_err());
    // Editing a file a browser editor holds: in that editor, which nobody can join (C2).
    t.exec(
        "insert into drive_wopi_lock (tenant_id, file, lock, holder, expires_at) values ($1, $2, 'browser:s1', 'alice', now() + interval '1 minute')",
        notes,
    )
    .await;
    assert_eq!(beat(&bob, notes, "view").await.unwrap()["present"], json!([{"name": "alice", "mode": "edit", "editor": "browser"}]));
    assert_eq!(beat(&alice, notes, "edit").await.unwrap()["present"], json!([{"name": "bob", "mode": "view"}]), "only editing is in the editor");
    t.exec("update drive_wopi_lock set lock = 'collabora-lock' where tenant_id = $1 and file = $2", notes).await;
    assert_eq!(who(&bob, notes.to_string()).await["present"], json!({notes.to_string(): [{"name": "alice", "mode": "edit"}]}), "the online editor is shared");
    t.exec("delete from drive_wopi_lock where tenant_id = $1 and file = $2", notes).await;
    beat(&alice, notes, "gone").await.unwrap();
    assert_eq!(beat(&bob, notes, "view").await.unwrap()["present"], json!([]), "alice left");
    t.exec("update drive_presence set seen_at = now() - interval '2 minutes' where tenant_id = $1 and file = $2", notes).await;
    assert_eq!(who(&alice, notes.to_string()).await["present"], json!({}), "a page that stopped reporting is gone");

    // Asking for access: the owner (or a team folder's managers) is told once a day; the answer
    // never says whether the item exists.
    let asked = t.ok(&gina, "request_access", json!({"item": notes, "message": "for the review"})).await;
    assert_eq!(asked, json!({"requested": true}));
    assert_eq!(told(&alice, "gina (gina@acme.test) asks for access to \"notes.txt\"").await, 1);
    assert_eq!(t.ok(&gina, "request_access", json!({"item": notes})).await, json!({"requested": true}));
    assert_eq!(told(&alice, "% asks for access to \"notes.txt\"").await, 1, "once a day");
    assert_eq!(t.ok(&gina, "request_access", json!({"item": Uuid::now_v7()})).await, json!({"requested": true}), "no such item: the same answer");
    assert_eq!(t.ok(&bob, "request_access", json!({"item": notes})).await, json!({"has_access": true}));
    t.ok(&gina, "request_access", json!({"item": eng})).await;
    assert_eq!(told(&alice, "% asks for access to \"Engineering\"").await, 1, "a team folder's manager is told");
    assert_eq!(told(&bob, "% asks for access to \"Engineering\"").await, 0, "an editor is not");
    t.consistent().await;

    // ── documents edited live (src/docs.rs; Ferrum docs/plan/collaboration.md, C3) ──
    use ferrum_kernel::{DocAccess, coedit};
    use yrs::{Transact, Xml, XmlElementPrelim, XmlFragment, XmlTextPrelim};
    let host = k.hooks.doc_host("drive").expect("Drive hosts live documents").clone();
    let made = t.json(t.site(Some(&alice.ctx), "POST", "/new", &[("kind", "fdoc"), ("name", "Brief")], &[], vec![]).await.unwrap());
    let brief = uid(&made);
    assert_eq!(
        (made["name"].as_str(), made["file_type"].as_str(), made["content_type"].as_str()),
        (Some("Brief.fdoc"), Some("Document"), Some("application/vnd.ferrum.doc"))
    );
    t.ok(&alice, "share", json!({"item": brief, "email": "bob@acme.test", "permission": "Comment"})).await;
    assert_eq!(host.access(&k, &alice.ctx, brief).await.unwrap(), DocAccess::Write);
    assert_eq!(host.access(&k, &bob.ctx, brief).await.unwrap(), DocAccess::Read, "comment access reads");
    assert_eq!(host.access(&k, &frank.ctx, brief).await.unwrap(), DocAccess::None, "no access, no document");
    assert_eq!(host.access(&k, &alice.ctx, notes).await.unwrap(), DocAccess::None, "not a live document");
    assert_eq!(host.initial(&k, tenant, brief).await.unwrap(), Some(vec![]), "a new document is empty");

    // What the editors typed, as the platform hands it over: a version, by the first of them.
    let typed = |words: &[&str]| {
        let doc = coedit::new_doc();
        let fragment = doc.get_or_insert_xml_fragment(coedit::FRAGMENT);
        let mut txn = doc.transact_mut();
        let h = fragment.push_back(&mut txn, XmlElementPrelim::empty("heading"));
        h.push_back(&mut txn, XmlTextPrelim::new("Q4 brief"));
        for w in words {
            let p = fragment.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
            p.push_back(&mut txn, XmlTextPrelim::new(*w));
        }
        drop(txn);
        doc
    };
    let first = typed(&["Goals"]);
    let state = coedit::encode(&first);
    host.saved(&k, tenant, brief, &state, &coedit::plain_text(&first), &[alice.id, bob.id]).await.unwrap();
    host.saved(&k, tenant, brief, &state, &coedit::plain_text(&first), &[alice.id]).await.unwrap();
    let versions = t.ok(&alice, "list_versions", json!({"file": brief})).await;
    let v = &versions["versions"][0];
    assert_eq!((versions["versions"].as_array().unwrap().len(), v["version"].as_i64()), (2, Some(2)), "unchanged content adds no version");
    assert_eq!((v["author"].as_str(), v["comment"].as_str()), (Some("alice@acme.test"), Some("Edited live by 2 people")));

    // Its editors kept typing: storage holds more than the last version, and everything reads that.
    let live = coedit::decode(&state);
    let change = {
        let fragment = live.get_or_insert_xml_fragment(coedit::FRAGMENT);
        let mut txn = live.transact_mut();
        let p = fragment.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
        p.push_back(&mut txn, XmlTextPrelim::new("Risks"));
        txn.encode_update_v1()
    };
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("insert into coedit_doc (tenant_id, package, id, seq, snapshot) values ($1, 'drive', $2, 1, $3)")
        .bind(tenant)
        .bind(brief)
        .bind(&state)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("insert into coedit_update (tenant_id, package, doc, seq, data) values ($1, 'drive', $2, 1, $3)")
        .bind(tenant)
        .bind(brief)
        .bind(&change)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let words = coedit::plain_text(&live);
    assert_eq!(words, "Q4 brief\nGoals\nRisks");
    let got = t.ok(&bob, "download", json!({"file": brief})).await;
    assert_eq!(got["text"], json!(words), "agents read its words, as typed");
    let txt = t.site(Some(&bob.ctx), "GET", &format!("/files/{brief}/content"), &[("format", "txt")], &[], vec![]).await.unwrap();
    assert_eq!((txt.content_type.as_str(), String::from_utf8(txt.body).unwrap()), ("text/plain; charset=utf-8", words.clone()));
    let page = t.site(Some(&bob.ctx), "GET", &format!("/files/{brief}/content"), &[("format", "html")], &[], vec![]).await.unwrap();
    let html = String::from_utf8(page.body.clone()).unwrap();
    // (The platform's exporter gives headings an id since Drive's 0.16.)
    assert!(html.contains("<title>Brief</title>") && html.contains(">Q4 brief</h1>") && html.contains("<p>Risks</p>"), "{html}");
    assert!(header(&page, "content-disposition").unwrap().starts_with("attachment; filename=\"Brief.html\""));
    assert!(header(&page, "content-security-policy").unwrap().contains("sandbox"));
    let old = t.site(Some(&bob.ctx), "GET", &format!("/files/{brief}/content"), &[("format", "txt"), ("version", "2")], &[], vec![]).await.unwrap();
    assert_eq!(String::from_utf8(old.body).unwrap(), "Q4 brief\nGoals", "a version reads as it was");
    let pdf = t.site(Some(&bob.ctx), "GET", &format!("/files/{brief}/content"), &[("format", "pdf")], &[], vec![]).await.unwrap_err();
    assert_eq!(code(&pdf), "unavailable", "no PDF renderer on this server: {pdf}");
    let copied = t.ok(&alice, "copy", json!({"item": brief, "to": alice.root})).await;
    let copy_text = t.ok(&alice, "download", json!({"file": uid(&copied)})).await;
    assert_eq!(copy_text["text"], json!(words), "a copy takes what its editors typed, not the last version");

    // Images in a document: kept by the document, shown to whoever may view it, carried by its
    // copies and by the files that travel (src/images.rs).
    let picture = |w: u32, h: u32, pad: usize| {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b.extend_from_slice(&[8, 6, 0, 0, 0]);
        b.resize(b.len() + pad, 3);
        b
    };
    let before = t.used(alice.space).await;
    let up = t.json(t.site(Some(&alice.ctx), "POST", &format!("/files/{brief}/images"), &[], &[], picture(640, 360, 1000)).await.unwrap());
    let image = uid(&up);
    assert_eq!((up["width"].as_i64(), up["height"].as_i64(), up["content_type"].as_str()), (Some(640), Some(360), Some("image/png")));
    let size = up["size"].as_i64().unwrap();
    assert_eq!(t.used(alice.space).await, before + size, "its space pays for it");
    let e = t.site(Some(&bob.ctx), "POST", &format!("/files/{brief}/images"), &[], &[], picture(10, 10, 10)).await.unwrap_err();
    assert_eq!(code(&e), "forbidden", "commenters add no images: {e}");
    let e =
        t.site(Some(&alice.ctx), "POST", &format!("/files/{brief}/images"), &[], &[], b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec()).await.unwrap_err();
    assert_eq!(code(&e), "validation_failed", "{e}");
    let e = t.site(Some(&alice.ctx), "POST", &format!("/files/{notes}/images"), &[], &[], picture(10, 10, 10)).await.unwrap_err();
    assert!(e.to_string().contains("images belong in documents"), "{e}");
    let shown = t.site(Some(&bob.ctx), "GET", &format!("/files/{brief}/images/{image}"), &[], &[], vec![]).await.unwrap();
    assert_eq!((shown.content_type.as_str(), shown.body.len() as i64), ("image/png", size), "a viewer sees it");
    assert!(header(&shown, "cache-control").unwrap().contains("immutable") && header(&shown, "content-security-policy").unwrap().contains("sandbox"));
    assert!(t.site(Some(&frank.ctx), "GET", &format!("/files/{brief}/images/{image}"), &[], &[], vec![]).await.is_err(), "not frank's document");
    assert!(t.site(Some(&alice.ctx), "GET", &format!("/files/{brief}/images/{}", Uuid::new_v4()), &[], &[], vec![]).await.is_err());
    // The editors put it in the document, described.
    let with_image = {
        let fragment = live.get_or_insert_xml_fragment(coedit::FRAGMENT);
        let mut txn = live.transact_mut();
        let node = fragment.push_back(&mut txn, XmlElementPrelim::empty(coedit::IMAGE));
        node.insert_attribute(&mut txn, "image", image.to_string());
        node.insert_attribute(&mut txn, "alt", "Launch timeline");
        txn.encode_update_v1()
    };
    t.exec_with("insert into coedit_update (tenant_id, package, doc, seq, data) values ($1, 'drive', $2, 2, $3)", brief, &with_image).await;
    let page = t.site(Some(&bob.ctx), "GET", &format!("/files/{brief}/content"), &[("format", "html")], &[], vec![]).await.unwrap();
    let html = String::from_utf8(page.body).unwrap();
    assert!(
        html.contains("<img src=\"data:image/png;base64,") && html.contains("alt=\"Launch timeline\""),
        "the page carries it: {}",
        &html[..html.len().min(600)]
    );
    let word = t.site(Some(&bob.ctx), "GET", &format!("/files/{brief}/content"), &[("format", "docx")], &[], vec![]).await.unwrap();
    assert_eq!(word.content_type, "application/vnd.openxmlformats-officedocument.wordprocessingml.document");
    assert!(header(&word, "content-disposition").unwrap().contains("Brief.docx"));
    assert!(word.body.starts_with(b"PK") && word.body.windows(21).any(|w| w == b"word/media/image1.png"), "the Word file carries it");
    let txt = t.site(Some(&bob.ctx), "GET", &format!("/files/{brief}/content"), &[("format", "txt")], &[], vec![]).await.unwrap();
    assert!(String::from_utf8(txt.body).unwrap().ends_with("Risks\nLaunch timeline"), "its description is among the words");
    // A copy shows it from a copy of its own; deleted for good, the copy's images are refunded.
    let second = t.ok(&alice, "copy", json!({"item": brief, "to": alice.root})).await;
    let second = uid(&second);
    let from_copy = t.site(Some(&alice.ctx), "GET", &format!("/files/{second}/images/{image}"), &[], &[], vec![]).await.unwrap();
    assert_eq!(from_copy.body.len() as i64, size);
    assert_eq!(t.scalar("select count(*) from drive_doc_image where tenant_id = $1 and id = $2", Some(image)).await, 2, "the copy keeps its own");
    // Pasted into another document, it shows there to those who may view the first, and a save
    // gives that document its own copy.
    let other = uid(&t.json(t.site(Some(&alice.ctx), "POST", "/new", &[("kind", "fdoc"), ("name", "Pasted")], &[], vec![]).await.unwrap()));
    assert!(t.site(Some(&alice.ctx), "GET", &format!("/files/{other}/images/{image}"), &[], &[], vec![]).await.is_ok(), "from where it is kept");
    let pasted = {
        let doc = coedit::new_doc();
        let fragment = doc.get_or_insert_xml_fragment(coedit::FRAGMENT);
        let mut txn = doc.transact_mut();
        let node = fragment.push_back(&mut txn, XmlElementPrelim::empty(coedit::IMAGE));
        node.insert_attribute(&mut txn, "image", image.to_string());
        drop(txn);
        coedit::encode(&doc)
    };
    host.saved(&k, tenant, other, &pasted, "", &[alice.id]).await.unwrap();
    assert_eq!(t.scalar("select count(*) from drive_doc_image where tenant_id = $1 and file = $2", Some(other)).await, 1, "adopted at the save");
    t.ok(&alice, "trash", json!({"item": second})).await;
    let before_purge = t.used(alice.space).await;
    t.ok(&alice, "delete_forever", json!({"item": second})).await;
    let after_purge = t.used(alice.space).await;
    assert!(before_purge - after_purge >= size, "its images are refunded with it: {before_purge} → {after_purge}");
    assert_eq!(t.scalar("select count(*) from drive_doc_image where tenant_id = $1 and file = $2", Some(second)).await, 0);
    t.consistent().await;

    // Nothing changes its content around the editor; it is never checked out.
    let e = t.no(&alice, "upload_version", json!({"file": brief, "text": "plain"})).await;
    assert!(e.to_string().contains("is edited live"), "{e}");
    let e = t.site(Some(&alice.ctx), "POST", &format!("/files/{brief}/versions"), &[], &[], b"bytes".to_vec()).await.unwrap_err();
    assert!(e.to_string().contains("is edited live"), "{e}");
    let e = t.no(&alice, "upload", json!({"folder": alice.root, "name": "Brief.fdoc", "text": "x", "on_conflict": "replace"})).await;
    assert!(e.to_string().contains("is edited live"), "{e}");
    let e = t.no(&alice, "check_out", json!({"file": brief})).await;
    assert!(e.to_string().contains("is edited live"), "{e}");

    // An old version comes back beside it, as a document of its own.
    let restored = t.ok(&alice, "restore_version", json!({"file": brief, "version": 1})).await;
    assert_eq!(restored["name"], json!("Brief (version 1).fdoc"));
    assert_eq!(t.ok(&alice, "list_versions", json!({"file": brief})).await["versions"][0]["version"], json!(2), "the live document is untouched");

    // Comments on the text: anchored where they were made, in threads, resolved when done.
    let at = |n: u32| json!({"type": {"client": 7, "clock": n}, "tname": null, "item": {"client": 7, "clock": n}, "assoc": 0});
    let range = json!({"from": at(3), "to": at(9)});
    let root = t.ok(&alice, "add_comment", json!({"file": brief, "body": "Can we say this sooner?", "anchor": range, "quote": "Goals"})).await;
    let thread = uid(&root);
    assert_eq!((root["anchor"].clone(), root["quote"].as_str()), (range.clone(), Some("Goals")));
    let reply = t.ok(&bob, "add_comment", json!({"file": brief, "body": "Moved it up", "reply_to": thread})).await;
    assert!(reply["mentioned"].as_array().unwrap().iter().any(|m| m == "alice@acme.test"), "the thread's author hears of replies: {reply}");
    for (bad, why) in [
        (json!({"file": brief, "body": "x", "reply_to": uid(&reply)}), "reply to the comment that starts the thread"),
        (json!({"file": brief, "body": "x", "reply_to": thread, "anchor": range}), "a reply is on its thread's text"),
        (json!({"file": notes, "body": "x", "reply_to": thread}), "is not a comment on this file"),
        (json!({"file": notes, "body": "x", "anchor": range}), "documents edited live only"),
        (json!({"file": brief, "body": "x", "anchor": {"from": at(1)}}), "must be {from, to}"),
        (json!({"file": brief, "body": "x", "quote": "loose"}), "goes with an anchor"),
    ] {
        let e = t.no(&alice, "add_comment", bad).await;
        assert!(format!("{e:?}").contains(why), "{why}: {e:?}");
    }
    let listed = t.ok(&bob, "list_comments", json!({"file": brief})).await;
    let mine = |id: Uuid| listed["comments"].as_array().unwrap().iter().find(|c| uid(c) == id).cloned().unwrap();
    assert_eq!((mine(thread)["anchor"].clone(), mine(uid(&reply))["reply_to"].as_str()), (range.clone(), Some(thread.to_string().as_str())));
    assert_eq!(t.ok(&bob, "resolve_comment", json!({"comment": thread})).await["resolved"], json!(true), "commenters resolve threads");
    let listed = t.ok(&alice, "list_comments", json!({"file": brief})).await;
    let root_now = listed["comments"].as_array().unwrap().iter().find(|c| uid(c) == thread).unwrap().clone();
    assert_eq!(root_now["resolved_by"].as_str(), Some("bob@acme.test"));
    assert!(root_now["resolved_at"].is_string());
    assert_eq!(t.ok(&alice, "resolve_comment", json!({"comment": thread, "resolved": false})).await["resolved"], json!(false));
    assert!(
        t.ok(&alice, "list_comments", json!({"file": brief})).await["comments"].as_array().unwrap().iter().all(|c| c["resolved_at"].is_null()),
        "open again"
    );
    let e = t.no(&alice, "resolve_comment", json!({"comment": uid(&reply)})).await;
    assert!(format!("{e:?}").contains("resolve the comment that starts the thread"), "{e:?}");
    assert!(t.no(&frank, "resolve_comment", json!({"comment": thread})).await.to_string().contains("not found"));
    t.ok(&alice, "delete_comment", json!({"comment": thread})).await;
    assert_eq!(
        t.scalar("select count(*) from e_drive_comment where tenant_id = $1 and reply_to = $2", Some(thread)).await,
        0,
        "a thread goes with its replies"
    );

    // Guests read it as a page, whatever link they have; only Download links get its words.
    let link = t.ok(&alice, "create_link", json!({"item": brief})).await;
    let token = link["token"].as_str().unwrap().to_string();
    let shown = t.site(None, "GET", &format!("/links/{token}/content"), &[("inline", "1")], &[], vec![]).await.unwrap();
    assert_eq!(shown.content_type, "text/html; charset=utf-8");
    assert!(String::from_utf8(shown.body.clone()).unwrap().contains("<p>Risks</p>"));
    assert_eq!(header(&shown, "cache-control"), Some("no-store"));
    assert!(t.site(None, "GET", &format!("/links/{token}/content"), &[("format", "txt")], &[], vec![]).await.is_err(), "a View link only shows it");

    // Documents for people and AI agents: made from Markdown, read back, added to while live.
    let made = t
        .ok(
            &alice,
            "create_document",
            json!({"title": "Launch notes", "markdown": "# Launch\n\n- [ ] book the hall\n- [x] invite press\n\n| Owner | Due |\n|---|---|\n| Ana | Friday |"}),
        )
        .await;
    let launch = uid(&made);
    assert_eq!((made["name"].as_str(), made["content_type"].as_str()), (Some("Launch notes.fdoc"), Some("application/vnd.ferrum.doc")));
    let md = t.ok(&alice, "read_document", json!({"file": launch})).await;
    let content = md["content"].as_str().unwrap();
    assert!(content.starts_with("# Launch\n\n- [ ] book the hall\n- [x] invite press\n\n| Owner | Due |\n|---|---|\n| Ana | Friday |"), "{content}");
    let added = t.ok(&alice, "append_to_document", json!({"file": launch, "markdown": "## Risks\n\nThe *venue* may move."})).await;
    assert_eq!(added["appended"], json!(true));
    let as_text = t.ok(&alice, "read_document", json!({"file": launch, "format": "text"})).await;
    assert!(as_text["content"].as_str().unwrap().ends_with("Risks\nThe venue may move."), "{as_text}");
    let html = t.ok(&alice, "read_document", json!({"file": launch, "format": "html", "version": 1})).await;
    assert!(html["content"].as_str().unwrap().contains(">Launch</h1>") && !html["content"].as_str().unwrap().contains("Risks"), "a version reads as it was");
    assert_eq!(t.scalar("select seq from coedit_doc where tenant_id = $1 and id = $2", Some(launch)).await, 1, "added as a change of the live document");
    t.hidden(&bob, "append_to_document", json!({"file": launch, "markdown": "sneaky"})).await;
    t.ok(&alice, "share", json!({"item": launch, "email": "bob@acme.test", "permission": "Comment"})).await;
    assert_eq!(code(&t.no(&bob, "append_to_document", json!({"file": launch, "markdown": "sneaky"})).await), "forbidden", "commenters only read");
    assert!(t.ok(&bob, "read_document", json!({"file": launch})).await["content"].as_str().unwrap().contains("## Risks"));
    let e = t.no(&alice, "read_document", json!({"file": notes})).await;
    assert!(e.to_string().contains("is not a document edited live"), "{e}");
    let e = t.no(&alice, "append_to_document", json!({"file": launch, "markdown": "   "})).await;
    assert_eq!(code(&e), "validation_failed");

    // Search finds documents by what they say, showing where; `live` keeps to documents.
    let found = t.ok(&alice, "search", json!({"query": "venue"})).await;
    let hit = found["items"].as_array().unwrap().iter().find(|i| uid(i) == launch).expect("found by its words");
    let snippet = hit["snippet"].as_str().unwrap();
    assert!(snippet.contains("Risks · The «venue» may move") && !snippet.contains('\n'), "{snippet}");
    let named = t.ok(&alice, "search", json!({"query": "Launch", "live": true})).await;
    assert!(named["items"].as_array().unwrap().iter().all(|i| i["content_type"] == "application/vnd.ferrum.doc"));
    let every = t.ok(&alice, "search", json!({"live": true})).await;
    let doc_names: Vec<String> = names(&every["items"]);
    assert!(doc_names.contains(&"Launch notes.fdoc".to_string()) && doc_names.iter().all(|n| n.ends_with(".fdoc")), "{doc_names:?}");
    let hit = bar(&alice, "venue").await;
    let hit = hit["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["url"] == json!(format!("/open/DriveFile/{launch}")))
        .expect("a document, found by its words")
        .clone();
    assert_eq!(hit["title"], json!("Launch notes"), "without .fdoc");
    assert!(hit["subtitle"].as_str().unwrap().contains("The venue may move") && !hit["subtitle"].as_str().unwrap().contains('«'), "{hit}");
    assert!(t.ok(&bob, "search", json!({"query": "venue"})).await["items"].as_array().unwrap().iter().any(|i| uid(i) == launch), "shared with bob");
    assert!(!t.ok(&frank, "search", json!({"query": "venue"})).await["items"].as_array().unwrap().iter().any(|i| uid(i) == launch), "not frank's");
    t.ok(&alice, "star", json!({"item": launch})).await;
    t.ok(&alice, "star", json!({"item": notes})).await;
    for view in ["recent", "starred"] {
        let all = t.ok(&alice, view, json!({})).await;
        let docs = t.ok(&alice, view, json!({"live": true})).await;
        assert!(all["items"].as_array().unwrap().len() > docs["items"].as_array().unwrap().len(), "{view}");
        assert!(docs["items"].as_array().unwrap().iter().all(|i| i["content_type"] == "application/vnd.ferrum.doc"), "{view}");
    }
    assert_eq!(names(&t.ok(&bob, "shared_with_me", json!({"live": true})).await["items"]), ["Launch notes.fdoc", "Brief.fdoc"], "newest share first");

    // Documents from before Drive kept their words get them from upkeep.
    t.exec("delete from drive_doc_words where tenant_id = $1 and file = $2", launch).await;
    assert!(!t.ok(&alice, "search", json!({"query": "venue"})).await["items"].as_array().unwrap().iter().any(|i| uid(i) == launch));
    ferrum_app_drive::maintenance(&k, tenant).await.unwrap();
    assert!(t.ok(&alice, "search", json!({"query": "venue"})).await["items"].as_array().unwrap().iter().any(|i| uid(i) == launch), "kept again");

    // In the trash nobody opens it; deleted for good, its live content goes too.
    t.ok(&alice, "trash", json!({"item": brief})).await;
    assert_eq!(host.access(&k, &alice.ctx, brief).await.unwrap(), DocAccess::None);
    host.saved(&k, tenant, brief, &coedit::encode(&live), &words, &[alice.id]).await.unwrap();
    assert_eq!(
        t.scalar("select count(*) from e_drive_file_version where tenant_id = $1 and file = $2", Some(brief)).await,
        2,
        "no versions while in the trash"
    );
    t.ok(&alice, "restore", json!({"item": brief})).await;
    assert_eq!(host.access(&k, &alice.ctx, brief).await.unwrap(), DocAccess::Write);
    t.ok(&alice, "trash", json!({"item": brief})).await;
    t.ok(&alice, "delete_forever", json!({"item": brief})).await;
    assert_eq!(t.scalar("select count(*) from coedit_doc where tenant_id = $1 and id = $2", Some(brief)).await, 0);
    assert_eq!(t.scalar("select count(*) from drive_doc_words where tenant_id = $1 and file = $2", Some(brief)).await, 0, "its words go too");

    {
        // drive-4: a version of a live document is put back in place, for everyone who has it open, and the text as it was is kept.
        macro_rules! seen {
            ($u:expr, $f:expr) => {
                t.ok($u, "list_versions", json!({"file": $f})).await["live_seen"].as_i64().expect("a live document says its last change")
            };
        }
        let plan = uid(&t.ok(&alice, "create_document", json!({"title": "Plan", "markdown": "# Plan\n\nGoals"})).await);
        t.ok(&alice, "append_to_document", json!({"file": plan, "markdown": "Risks"})).await;
        let changes = t.scalar("select count(*) from coedit_update where tenant_id = $1 and doc = $2", Some(plan)).await;
        // (a) a_live_document_is_restored_in_place
        let restored = t.ok(&alice, "restore_version", json!({"file": plan, "version": 1, "in_place": true, "seen": seen!(&alice, plan)})).await;
        assert_eq!(
            (restored["restored_from"].as_i64(), restored["kept_as"].as_i64(), restored["unchanged"].as_bool()),
            (Some(1), Some(2), Some(false)),
            "{restored}"
        );
        let now = t.ok(&alice, "read_document", json!({"file": plan, "format": "text"})).await["content"].as_str().unwrap().to_string();
        assert!(now.contains("Goals") && !now.contains("Risks"), "the document reads as version 1: {now}");
        let versions = t.ok(&alice, "list_versions", json!({"file": plan})).await;
        assert_eq!((versions["versions"][0]["version"].as_i64(), versions["versions"][0]["comment"].as_str()), (Some(2), Some("Before restoring version 1")));
        let before = t.ok(&alice, "read_document", json!({"file": plan, "format": "text", "version": 2})).await["content"].as_str().unwrap().to_string();
        assert!(before.contains("Risks"), "what it said is kept as a version: {before}");
        // (b) the_restore_is_one_change_others_receive
        assert_eq!(
            t.scalar("select count(*) from coedit_update where tenant_id = $1 and doc = $2", Some(plan)).await,
            changes + 1,
            "one change in the document's sequence"
        );
        // (c) restoring_what_it_already_says_changes_nothing
        let activity = "select count(*) from e_drive_activity where tenant_id = $1 and file = $2 and action = 'Restore Version'";
        let (logged, kept) =
            (t.scalar(activity, Some(plan)).await, t.scalar("select count(*) from e_drive_file_version where tenant_id = $1 and file = $2", Some(plan)).await);
        let again = t.ok(&alice, "restore_version", json!({"file": plan, "version": 1, "in_place": true, "seen": seen!(&alice, plan)})).await;
        assert_eq!((again["unchanged"].as_bool(), again["kept_as"].is_null()), (Some(true), true), "{again}");
        assert_eq!(t.scalar(activity, Some(plan)).await, logged, "no activity");
        assert_eq!(t.scalar("select count(*) from e_drive_file_version where tenant_id = $1 and file = $2", Some(plan)).await, kept, "no version");
        assert_eq!(t.scalar("select count(*) from coedit_update where tenant_id = $1 and doc = $2", Some(plan)).await, changes + 1, "no second change");
        // (d) restore_in_place_needs_edit: a commenter and a stranger are refused, and nothing changes
        t.ok(&alice, "share", json!({"item": plan, "email": "bob@acme.test", "permission": "Comment"})).await;
        t.ok(&alice, "append_to_document", json!({"file": plan, "markdown": "More"})).await;
        let changes = t.scalar("select count(*) from coedit_update where tenant_id = $1 and doc = $2", Some(plan)).await;
        assert_eq!(
            code(&t.no(&bob, "restore_version", json!({"file": plan, "version": 1, "in_place": true, "seen": 0})).await),
            "forbidden",
            "commenters only read"
        );
        t.hidden(&frank, "restore_version", json!({"file": plan, "version": 1, "in_place": true, "seen": 0})).await;
        assert_eq!(t.scalar("select count(*) from coedit_update where tenant_id = $1 and doc = $2", Some(plan)).await, changes, "refused: nothing changed");
        assert!(t.ok(&alice, "read_document", json!({"file": plan, "format": "text"})).await["content"].as_str().unwrap().contains("More"));
        // (e) in_place_is_for_live_documents
        let ordinary = uid(&t.upload(&alice, alice.root, "plain-check.docx", b"not a live document").await);
        let e = t.no(&alice, "restore_version", json!({"file": ordinary, "version": 1, "in_place": true, "seen": 0})).await;
        assert_eq!(code(&e), "validation_failed");
        assert!(e.to_string().contains("in_place"), "{e}");
        // (h) a_newer_change_refuses_the_restore: someone typed after the list was read
        t.ok(&alice, "share", json!({"item": plan, "email": "bob@acme.test", "permission": "Edit"})).await;
        let looked = seen!(&alice, plan);
        let versions_before = t.scalar("select count(*) from e_drive_file_version where tenant_id = $1 and file = $2", Some(plan)).await;
        t.ok(&bob, "append_to_document", json!({"file": plan, "markdown": "Bob's words"})).await;
        let e = t.no(&alice, "restore_version", json!({"file": plan, "version": 1, "in_place": true, "seen": looked})).await;
        assert!(code(&e) == "conflict" && e.to_string().contains("the document changed since you looked at it"), "{e}");
        let still = t.ok(&alice, "read_document", json!({"file": plan, "format": "text"})).await["content"].as_str().unwrap().to_string();
        assert!(still.trim_end().ends_with("Bob's words"), "Bob's words are still there: {still}");
        assert_eq!(
            t.scalar("select count(*) from e_drive_file_version where tenant_id = $1 and file = $2", Some(plan)).await,
            versions_before,
            "no version made"
        );
        let now = seen!(&alice, plan);
        assert!(now > looked, "the list moved on");
        let done = t.ok(&alice, "restore_version", json!({"file": plan, "version": 1, "in_place": true, "seen": now})).await;
        assert_eq!(done["unchanged"], json!(false), "{done}");
        // (i) in_place_without_seen_is_refused
        let e = t.no(&alice, "restore_version", json!({"file": plan, "version": 1, "in_place": true})).await;
        assert_eq!(code(&e), "validation_failed");
        assert!(e.to_string().contains("list_versions answers it as live_seen"), "{e}");
        // (j) a_viewer_is_refused_by_the_platform_too: past restore_version's own Edit check, the platform asks the document's host
        t.ok(&alice, "share", json!({"item": plan, "email": "bob@acme.test", "permission": "View"})).await;
        {
            let to = coedit::encode(&typed(&["anything"]));
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let e = k.replace_document(&bob.ctx, &mut tx, "drive", plan, None, &to, seen!(&alice, plan)).await.expect_err("a viewer cannot put a version back");
            assert!(code(&e) == "forbidden" && e.to_string().contains("not put a version of it back"), "{e}");
        }
        // (k) list_versions_of_an_ordinary_file_says_live_seen_null
        assert!(t.ok(&alice, "list_versions", json!({"file": ordinary})).await["live_seen"].is_null());
        // (f) a_document_never_opened_live_is_restored_from_its_version
        let cold = uid(&t.ok(&alice, "create_document", json!({"title": "Cold", "markdown": "First words"})).await);
        let second = typed(&["Second words"]);
        host.saved(&k, tenant, cold, &coedit::encode(&second), &coedit::plain_text(&second), &[alice.id]).await.unwrap();
        assert_eq!(t.scalar("select count(*) from coedit_doc where tenant_id = $1 and id = $2", Some(cold)).await, 0, "never opened live");
        let back = t.ok(&alice, "restore_version", json!({"file": cold, "version": 1, "in_place": true, "seen": seen!(&alice, cold)})).await;
        assert_eq!((back["restored_from"].as_i64(), back["unchanged"].as_bool()), (Some(1), Some(false)), "{back}");
        let text = t.ok(&alice, "read_document", json!({"file": cold, "format": "text"})).await["content"].as_str().unwrap().to_string();
        assert!(text.contains("First words") && !text.contains("Second words"), "{text}");
        // (g) a_failed_keep_rolls_the_restore_back: the workspace's room for the kept version is gone
        let hank = t.user("hank@acme.test", &["Drive User"]).await;
        let tight = uid(&t.ok(&hank, "create_document", json!({"title": "Tight", "markdown": "Kept words"})).await);
        t.ok(&hank, "append_to_document", json!({"file": tight, "markdown": "Typed since"})).await;
        let used = t.used(hank.space).await;
        k.update(&erin.ctx, "DriveSpace", hank.space, obj(json!({"quota_mb": 1})), None).await.expect("an administrator sets a quota");
        t.exec(&format!("update e_drive_space set used_bytes = {} where tenant_id = $1 and id = $2", 1 << 20), hank.space).await;
        let changes = t.scalar("select count(*) from coedit_update where tenant_id = $1 and doc = $2", Some(tight)).await;
        let e = t.no(&hank, "restore_version", json!({"file": tight, "version": 1, "in_place": true, "seen": seen!(&hank, tight)})).await;
        assert!(e.to_string().contains("storage quota exceeded"), "{e}");
        assert_eq!(
            t.scalar("select count(*) from coedit_update where tenant_id = $1 and doc = $2", Some(tight)).await,
            changes,
            "the replacement rolled back with it"
        );
        assert!(
            t.ok(&hank, "read_document", json!({"file": tight, "format": "text"})).await["content"].as_str().unwrap().contains("Typed since"),
            "nothing typed is lost"
        );
        t.exec(&format!("update e_drive_space set used_bytes = {used} where tenant_id = $1 and id = $2"), hank.space).await;
        t.consistent().await;
    }

    // Templates for new Office files: Drive's own, built here, and the workspace's, which a Drive
    // administrator saves from a file as it was then.
    let listed = t.ok(&alice, "list_templates", json!({})).await;
    let builtins = listed["templates"].as_array().unwrap().clone();
    assert!(builtins.len() >= 9 && builtins.iter().all(|t| t["builtin"] == json!(true)), "{listed}");
    for kind in ["docx", "xlsx", "pptx"] {
        assert!(builtins.iter().any(|t| t["kind"] == kind), "{kind}");
    }
    assert_eq!(listed["manage"], json!(false), "alice does not manage templates");
    assert_eq!(t.ok(&erin, "list_templates", json!({})).await["manage"], json!(true));
    let sheets = t.ok(&alice, "list_templates", json!({"kind": "xlsx"})).await;
    assert!(sheets["templates"].as_array().unwrap().iter().all(|t| t["kind"] == "xlsx"), "{sheets}");
    assert_eq!(code(&t.no(&alice, "list_templates", json!({"kind": "exe"})).await), "validation_failed");
    // A file from one is a real file of its kind, named after the template unless named, its
    // space paying for it.
    let used_before = t.used(alice.space).await;
    let budget = t.ok(&alice, "create_from_template", json!({"template": "expense-report"})).await;
    assert_eq!(
        (budget["name"].as_str(), budget["content_type"].as_str()),
        (Some("Expense report.xlsx"), Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"))
    );
    assert!(t.used(alice.space).await > used_before, "her space pays for it");
    let named = t.ok(&alice, "create_from_template", json!({"template": "budget", "name": "Q3 plan.xlsx"})).await;
    assert_eq!(named["name"], "Q3 plan.xlsx", "a name already ending in the kind keeps it");
    assert_eq!(t.ok(&alice, "create_from_template", json!({"template": "budget", "name": "Q3 plan"})).await["name"], "Q3 plan (2).xlsx");
    let made = t.site(Some(&alice.ctx), "POST", "/new", &[("template", "meeting-notes"), ("name", "Standup")], &[], vec![]).await.unwrap();
    assert_eq!(made.status, 201);
    let standup = t.json(made);
    assert_eq!(standup["name"], "Standup.docx", "the Site makes one too, as the web app does");
    let word = t.site(Some(&alice.ctx), "GET", &format!("/files/{}/content", uid(&standup)), &[], &[], vec![]).await.unwrap();
    assert!(word.body.starts_with(b"PK") && word.body.windows(17).any(|w| w == b"word/document.xml"), "a Word file");
    let e = t.site(Some(&alice.ctx), "POST", "/new", &[("template", "budget"), ("kind", "docx")], &[], vec![]).await.unwrap_err();
    assert!(format!("{e:?}").contains("the template makes a xlsx file"), "{e:?}");
    assert_eq!(code(&t.no(&alice, "create_from_template", json!({"template": "no-such"})).await), "not_found");
    t.hidden(&frank, "create_from_template", json!({"template": "budget", "folder": alice.root})).await;
    // Saving one: Drive administrators, from documents, spreadsheets and presentations.
    let e = t.no(&alice, "save_as_template", json!({"file": uid(&budget)})).await;
    assert_eq!(code(&e), "forbidden", "{e}");
    let text = t.upload(&alice, alice.root, "plain.txt", b"just words").await;
    let e = t.no(&erin, "save_as_template", json!({"file": uid(&text)})).await;
    assert!(format!("{e:?}").contains("a template is a document, spreadsheet or presentation"), "{e:?}");
    let e = t.no(&erin, "save_as_template", json!({"file": launch})).await;
    assert!(format!("{e:?}").contains("a template is a document"), "live documents have Docs' own templates: {e:?}");
    let original = t.site(Some(&alice.ctx), "GET", &format!("/files/{}/content", uid(&budget)), &[], &[], vec![]).await.unwrap().body;
    let saved = t.ok(&erin, "save_as_template", json!({"file": uid(&budget), "title": " Quarterly budget ", "category": "Finance", "description": "  "})).await;
    let template = uid(&saved);
    assert_eq!((saved["title"].as_str(), saved["kind"].as_str()), (Some("Quarterly budget"), Some("xlsx")));
    // Later versions of the file change nothing: the template kept its own copy.
    t.site(Some(&alice.ctx), "POST", &format!("/files/{}/versions", uid(&budget)), &[], &[], b"PK\x03\x04 not the budget any more".to_vec()).await.unwrap();
    let ours = t.ok(&frank, "list_templates", json!({"kind": "xlsx"})).await;
    let entry = ours["templates"].as_array().unwrap().iter().find(|t| t["id"] == json!(template)).cloned().expect("everyone sees it");
    assert_eq!(
        (entry["builtin"].clone(), entry["category"].clone(), entry["description"].clone(), entry["size"].clone()),
        (json!(false), json!("Finance"), Value::Null, json!(original.len()))
    );
    let copy = t.ok(&frank, "create_from_template", json!({"template": template})).await;
    assert_eq!(copy["name"], "Quarterly budget.xlsx", "frank uses it without access to alice's file");
    let got = t.site(Some(&frank.ctx), "GET", &format!("/files/{}/content", uid(&copy)), &[], &[], vec![]).await.unwrap().body;
    assert_eq!(got, original, "as the file was when it was saved");
    assert_eq!(t.scalar("select count(*) from file_object where tenant_id = $1 and entity = 'DriveTemplate' and record_id = $2", Some(template)).await, 1);
    let e = k.insert(&admin, "DriveTemplate", obj(json!({"title": "forged", "file_kind": "docx"}))).await.expect_err("direct write");
    assert_eq!(code(&e), "forbidden", "templates change only through Drive's actions");
    // Deleting one: Drive administrators, the workspace's only; files made from it stay.
    assert_eq!(code(&t.no(&alice, "delete_template", json!({"template": template})).await), "forbidden");
    assert_eq!(code(&t.no(&erin, "delete_template", json!({"template": "budget"})).await), "invalid", "Drive's own stay");
    t.ok(&erin, "delete_template", json!({"template": template})).await;
    assert!(!t.ok(&frank, "list_templates", json!({})).await["templates"].as_array().unwrap().iter().any(|t| t["id"] == json!(template)));
    assert_eq!(
        t.scalar("select count(*) from file_object where tenant_id = $1 and entity = 'DriveTemplate' and record_id = $2", Some(template)).await,
        0,
        "its bytes go"
    );
    assert_eq!(code(&t.no(&erin, "delete_template", json!({"template": template})).await), "not_found");
    assert_eq!(code(&t.no(&frank, "create_from_template", json!({"template": template})).await), "not_found");
    assert_eq!(t.site(Some(&frank.ctx), "GET", &format!("/files/{}/content", uid(&copy)), &[], &[], vec![]).await.unwrap().body, original);

    // An upload sent again with its Idempotency-Key (its page went away before it heard back) gets
    // the file the first made: one file, its bytes stored once; the same key for other bytes is refused.
    let key = [("idempotency-key", "upload-0b4f8a5e-9d1c-4c7e-8f00-1234567890ab")];
    let stored_before = store.0.lock().unwrap().len();
    let first = t.site(Some(&alice.ctx), "POST", "/upload", &[("name", "again.txt")], &key, b"same bytes".to_vec()).await.unwrap();
    let again = t.site(Some(&alice.ctx), "POST", "/upload", &[("name", "again.txt")], &key, b"same bytes".to_vec()).await.unwrap();
    assert_eq!((first.status, again.status), (201, 200));
    assert_eq!(uid(&t.json(first)), uid(&t.json(again)), "the second request returns the first's file");
    assert_eq!(store.0.lock().unwrap().len(), stored_before + 1, "the bytes are stored once");
    let n: i64 = t.scalar("select count(*) from e_drive_file where tenant_id = $1 and name like 'again%' and $2::uuid is null", None).await;
    assert_eq!(n, 1, "one file");
    let e = t.site(Some(&alice.ctx), "POST", "/upload", &[("name", "again.txt")], &key, b"other bytes".to_vec()).await.expect_err("a key reused");
    assert_eq!(code(&e), "invalid");
    // Without a key, the same upload is a second file (people upload twice on purpose).
    t.site(Some(&alice.ctx), "POST", "/upload", &[("name", "again.txt")], &[], b"same bytes".to_vec()).await.unwrap();
    // ───────────── someone leaves ─────────────
    let drain = || async { while t.k.dispatch_outbox_once().await.unwrap() > 0 {} };
    let leaver = t.user("parting@acme.test", &["Drive User"]).await;
    let heir = t.user("successor@acme.test", &["Drive User"]).await;
    let kept = uid(&t.upload(&leaver, leaver.root, "handover notes.txt", b"what I was doing").await);
    t.ok(&leaver, "check_out", json!({"file": kept})).await;
    let link = uid(&t.ok(&leaver, "create_link", json!({"item": kept})).await);
    // A link of the workspace's own (FEO-036): someone of the workspace who can manage what it shares
    // answers for it, and it outlives its maker.
    let refused = |e: Error| match e {
        Error::Validation(v) => (v[0].field.clone(), v[0].message.clone()),
        e => panic!("{e:?}"),
    };
    t.ok(&leaver, "share", json!({"item": kept, "email": "alice@acme.test", "permission": "Manage"})).await;
    let (field, why) = refused(t.no(&leaver, "create_link", json!({"item": kept, "answerable": "successor@acme.test"})).await);
    assert_eq!((field.as_str(), why.contains("manage")), ("answerable", true), "the heir cannot manage it yet: {why}");
    let (field, why) = refused(t.no(&leaver, "create_link", json!({"item": kept, "answerable": "stranger@elsewhere.test"})).await);
    assert_eq!((field.as_str(), why.contains("workspace")), ("answerable", true), "{why}");
    let stays = t.ok(&leaver, "create_link", json!({"item": kept, "answerable": " Alice@acme.test"})).await;
    assert_eq!((stays["belongs_to"].clone(), stays["answerable"].clone()), (json!("The Workspace"), json!("alice@acme.test")));
    let stays = uid(&stays);
    let answered = uid(&t.ok(&leaver, "create_link", json!({"item": kept, "answerable": "parting@acme.test"})).await);
    let theirs = uid(&t.upload(&alice, alice.root, "for leaver.txt", b"a note").await);
    t.ok(&alice, "share", json!({"item": theirs, "email": "parting@acme.test", "permission": "View"})).await;
    t.no(&heir, "item_info", json!({"item": kept})).await;
    t.k.deprovision_user(&admin, leaver.id, Some(heir.id), "left the company").await.expect("deprovisioned");
    drain().await;
    // a_deactivated_person_is_refused: a call made for someone who has left reaches nothing, not even their own space.
    let gone_call = k.run_action(&ferrum_domain::util::elevated(&leaver.ctx), "DriveSpace", leaver.space, "list_folder", json!({})).await;
    assert!(gone_call.is_err(), "a call for someone deactivated: {gone_call:?}");
    assert_eq!(
        t.scalar("select count(*) from e_drive_share where tenant_id = $1 and email = 'parting@acme.test' and file = $2", Some(theirs)).await,
        0,
        "what was shared with them ends"
    );
    assert_eq!(
        t.scalar("select count(*) from e_drive_file where tenant_id = $1 and id = $2 and locked_by is null and owner = 'successor@acme.test'", Some(kept))
            .await,
        1,
        "their file opens up, and is the heir's"
    );
    assert_eq!(
        t.scalar("select count(*) from e_drive_link where tenant_id = $1 and id = $2 and not revoked and shared_by = 'successor@acme.test'", Some(link)).await,
        1,
        "their link has someone to answer for it"
    );
    let outcome = |id: Uuid, wanted: &'static str| {
        let t = &t;
        async move {
            let sql = format!("select count(*) from e_drive_link where tenant_id = $1 and id = $2 and {wanted} and left_at is not null");
            t.scalar(&sql, Some(id)).await
        }
    };
    assert_eq!(outcome(link, "on_leaving = 'Passed On' and left_by = 'parting@acme.test'").await, 1, "and says so");
    assert_eq!(
        outcome(stays, "not revoked and on_leaving = 'Stayed' and answerable = 'alice@acme.test' and shared_by = 'parting@acme.test'").await,
        1,
        "the workspace's link stays as it was, answered for by Alice"
    );
    assert_eq!(
        outcome(answered, "not revoked and on_leaving = 'Passed On' and answerable = 'successor@acme.test' and belongs_to = 'The Workspace'").await,
        1,
        "the one they answered for passes to the heir and stays the workspace's"
    );
    assert!(t.act(&heir, "item_info", json!({"item": kept})).await.is_ok(), "and the heir reaches what they kept");
    let again = t.k.hand_over_work(&admin, leaver.id, heir.id, "repeated").await;
    assert!(again.is_ok(), "{again:?}");
    drain().await;
    assert_eq!(t.scalar("select count(*) from e_drive_share where tenant_id = $1 and folder = $2", Some(leaver.root)).await, 1, "repeating adds nothing");

    // With nobody taking over, their links stop, unless the workspace keeps them.
    let gone = t.user("departed@acme.test", &["Drive User"]).await;
    let orphan = uid(&t.upload(&gone, gone.root, "public.txt", b"for the world").await);
    let orphan_link = uid(&t.ok(&gone, "create_link", json!({"item": orphan})).await);
    t.ok(&gone, "share", json!({"item": orphan, "email": "alice@acme.test", "permission": "Manage"})).await;
    let independent = uid(&t.ok(&gone, "create_link", json!({"item": orphan, "answerable": "alice@acme.test"})).await);
    let joint = uid(&t.upload(&alice, alice.root, "joint.txt", b"ours").await);
    t.ok(&alice, "share", json!({"item": joint, "email": "departed@acme.test", "permission": "Manage"})).await;
    let answered_by_gone = uid(&t.ok(&alice, "create_link", json!({"item": joint, "answerable": "departed@acme.test"})).await);
    t.k.deprovision_user(&admin, gone.id, None, "left").await.unwrap();
    drain().await;
    assert_eq!(outcome(orphan_link, "revoked and on_leaving = 'Stopped' and left_by = 'departed@acme.test'").await, 1, "the link that depended on them stops");
    assert_eq!(outcome(independent, "not revoked and on_leaving = 'Stayed'").await, 1, "the one the workspace owns stays, with Alice answering for it");
    assert_eq!(outcome(answered_by_gone, "revoked and on_leaving = 'Stopped'").await, 1, "one nobody answers for any more stops");
    let listed = t.ok(&alice, "list_links", json!({"item": orphan})).await;
    let row = listed["links"].as_array().unwrap().iter().find(|l| uid(l) == independent).unwrap().clone();
    assert_eq!(
        (row["belongs_to"].clone(), row["answerable"].clone(), row["left_by"].clone(), row["on_leaving"].clone(), row["active"].clone()),
        (json!("The Workspace"), json!("alice@acme.test"), json!("departed@acme.test"), json!("Stayed"), json!(true)),
        "the share dialog says whose it is and what became of it"
    );
    let row = listed["links"].as_array().unwrap().iter().find(|l| uid(l) == orphan_link).unwrap().clone();
    assert_eq!((row["belongs_to"].clone(), row["on_leaving"].clone(), row["active"].clone()), (json!("Its Maker"), json!("Stopped"), json!(false)));
    let keeps = t.user("staying-links@acme.test", &["Drive User"]).await;
    let public = uid(&t.upload(&keeps, keeps.root, "brochure.txt", b"for the world").await);
    let kept_link = uid(&t.ok(&keeps, "create_link", json!({"item": public})).await);
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query("update e_drive_settings set links_after_leaving = 'Keep' where tenant_id = $1").bind(t.tenant).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    t.k.deprovision_user(&admin, keeps.id, None, "left").await.unwrap();
    drain().await;
    assert_eq!(
        t.scalar("select count(*) from e_drive_link where tenant_id = $1 and id = $2 and not revoked", Some(kept_link)).await,
        1,
        "the workspace chose to keep them"
    );
    assert_eq!(outcome(kept_link, "on_leaving = 'Kept' and left_by = 'staying-links@acme.test'").await, 1);
    // The access review: every link a departure went through, and what became of it.
    let review =
        ferrum_domain::reports::run(&k, &erin.ctx, "drive_shared_externally", &HashMap::from([("status".to_string(), "Through Departures".to_string())]))
            .await
            .expect("the access review");
    let mut seen: Vec<(String, String, bool)> = review["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["left_by"].as_str().unwrap().to_string(), r["on_leaving"].as_str().unwrap().to_string(), r["active"] == json!(true)))
        .collect();
    seen.sort();
    let who = |a: &str, b: &str, c: bool| (a.to_string(), b.to_string(), c);
    assert_eq!(
        seen,
        [
            who("departed@acme.test", "Stayed", true),
            who("departed@acme.test", "Stopped", false),
            who("departed@acme.test", "Stopped", false),
            who("parting@acme.test", "Passed On", true),
            who("parting@acme.test", "Passed On", true),
            who("parting@acme.test", "Stayed", true),
            who("staying-links@acme.test", "Kept", true),
        ]
    );

    // A file past the most one request carries goes to the platform in parts that survive a
    // dropped connection, and Drive adopts it: the caller's own, not yet anyone's, once, within the
    // workspace's limit on a file.
    let adopt = |name: &'static str, file: String, on: &'static str| {
        let (t, ctx) = (&t, alice.ctx.clone());
        async move { t.site(Some(&ctx), "POST", "/adopt", &[("name", name), ("file", file.as_str()), ("on_conflict", on)], &[], vec![]).await }
    };
    let stored_id = |v: Value| v["id"].as_str().unwrap().to_string();
    let parts = t.k.store_file(&alice.ctx, None, "adopted.bin", "text/plain", &vec![b'p'; 300_000]).await.expect("stored in parts");
    let adopted = t.json(adopt("adopted.bin", stored_id(parts.clone()), "keep_both").await.expect("adopted"));
    assert_eq!(
        (adopted["name"].clone(), adopted["size"].clone(), adopted["content_type"].clone()),
        (json!("adopted.bin"), json!(300_000), json!("application/octet-stream")),
        "a type from its name alone: text cannot be told without its bytes"
    );
    let path = format!("/files/{}/content", uid(&adopted));
    let raw = t.site_raw(Some(&alice.ctx), "GET", &path, &[], &[], vec![]).await.expect("its content");
    let named = raw.headers.iter().find(|(h, _)| h == ferrum_kernel::hooks::STREAM_FILE_HEADER).map(|(_, v)| v.clone());
    assert_eq!(named, Some(stored_id(parts.clone())), "the stored file itself, streamed");
    assert_eq!(t.site(Some(&alice.ctx), "GET", &path, &[], &[], vec![]).await.expect("its content").body, vec![b'p'; 300_000]);
    assert_eq!(code(&adopt("again.txt", stored_id(parts), "keep_both").await.expect_err("adopted once")), "not_found");
    // The page's route runs the operation drive.drive_space.adopt; an agent runs it by the same door.
    let by_agent = stored_id(t.k.store_file(&alice.ctx, None, "agent.bin", "text/plain", b"from an agent").await.expect("stored"));
    let made = t.ok(&alice, "adopt", json!({"file": by_agent, "name": "agent.bin"})).await;
    assert_eq!((made["name"].clone(), made["size"].clone(), made["parent"].clone()), (json!("agent.bin"), json!(13), json!(alice.root)));
    let bobs_own = stored_id(t.k.store_file(&bob.ctx, None, "b2.txt", "text/plain", b"bob's own").await.expect("stored"));
    assert_eq!(code(&t.no(&alice, "adopt", json!({"file": bobs_own, "name": "b2.txt"})).await), "not_found", "only one's own stored files");
    t.k.remove_file(&bob.ctx, bobs_own.parse().unwrap()).await.expect("removed");
    let past = stored_id(t.k.store_file(&alice.ctx, None, "big.txt", "text/plain", &big).await.expect("stored"));
    let e = adopt("big.txt", past.clone(), "keep_both").await.expect_err("past the workspace's limit");
    assert!(code(&e) == "validation_failed" && format!("{e:?}").contains("limited to 2 MB"), "{e:?}");
    let bobs = stored_id(t.k.store_file(&bob.ctx, None, "b.txt", "text/plain", b"bob's").await.expect("stored"));
    assert_eq!(code(&adopt("b.txt", bobs.clone(), "keep_both").await.expect_err("not hers")), "not_found");
    let live = stored_id(t.k.store_file(&alice.ctx, None, "n.txt", "text/plain", b"x").await.expect("stored"));
    assert_eq!(code(&adopt("notes.fdoc", live.clone(), "keep_both").await.expect_err("a live document")), "validation_failed");
    assert_eq!(code(&adopt("adopted.bin", live.clone(), "fail").await.expect_err("the name is taken")), "conflict");
    // Stored files no one adopted are their uploaders' to remove.
    for (ctx, id) in [(&alice.ctx, past), (&bob.ctx, bobs), (&alice.ctx, live)] {
        t.k.remove_file(ctx, id.parse().unwrap()).await.expect("removed");
    }

    t.consistent().await;

    // ── a replica whose vault is closed: Drive refuses to sign or check, plainly, and signs nothing else ──
    // (Last: registering Drive again gives the process this kernel's handle.)
    let closed_db = Db::connect(DbConfig { url: db_url, max_connections: 8, ..Default::default() }).await.expect("connect");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("drive", &[], ferrum_app_drive::register);
    let closed = Kernel::boot(closed_db, drive_catalog(), hooks, KernelSettings::default(), None).await.expect("it starts with the vault closed");
    let site = closed.hooks.site("drive").unwrap().clone();
    let alice_there = closed.load_ctx(tenant, alice.id, None, "it".into()).await.unwrap();
    let refusals = [
        site.handle(&closed, request(tenant, Some(&alice_there), "POST", &format!("/editor/{doc}"), &[], &[], vec![])).await.expect_err("no token"),
        site.handle(&closed, request(tenant, None, "GET", &format!("/wopi/files/{doc}"), &[("access_token", &kept_wopi)], &[], vec![]))
            .await
            .expect_err("no check"),
        site.handle(
            &closed,
            request(tenant, None, "POST", &format!("/links/{lt}/unlock"), &[], &[], serde_json::to_vec(&json!({"password": "open sesame"})).unwrap()),
        )
        .await
        .expect_err("no grant"),
        site.handle(&closed, request(tenant, None, "GET", &tok(&lt), &[], &[("x-drive-grant", &grant)], vec![])).await.expect_err("no check of a grant"),
    ];
    for e in refusals {
        assert_eq!(code(&e), "unavailable", "{e}");
        assert_eq!(
            e.to_string(),
            "Drive cannot sign or check links and editor sessions right now: its keys are unavailable",
            "plain, and nothing of how the server is set up"
        );
    }
    let open = site.handle(&closed, request(tenant, None, "GET", &tok(&plain), &[], &[], vec![])).await.expect("a link without a password needs no key");
    assert_eq!(open.status, 200);
}

/// An editor server that only answers discovery: Writer for docx, Calc for xlsx, Impress for pptx (to edit or to look).
async fn fake_editor() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const XML: &str = r#"<wopi-discovery><net-zone name="external-http">
<app name="writer"><action default="true" ext="docx" name="edit" urlsrc="http://office.test/browser/x/cool.html?"/></app>
<app name="calc"><action default="true" ext="xlsx" name="edit" urlsrc="http://office.test/browser/x/cool.html?"/></app>
<app name="impress"><action default="true" ext="pptx" name="edit" urlsrc="http://office.test/browser/x/cool.html?"/><action ext="pptx" name="view" urlsrc="http://office.test/browser/x/cool.html?"/></app>
</net-zone></wopi-discovery>"#;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let reply = format!("HTTP/1.1 200 OK\r\ncontent-type: text/xml\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{XML}", XML.len());
                let _ = s.write_all(reply.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}
