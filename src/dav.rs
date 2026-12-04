//! WebDAV for Drive (design S7, 2.9), written against `dav-server` 0.12: Drive's tree as three collections (`My Folders`,
//! `Team Folders`, `Shared With Me`), every write the same function the action uses (so names, quota, locks, trash and
//! activity are Drive's), the library doing the protocol (PROPFIND, MOVE, COPY, LOCK and the rest).
//!
//! A person reaches it with an app password of scope `dav` (the platform's route authenticates and hands the request to
//! Drive's site as `dav/...`). Everything is checked as that person: a name that resolves is one they may view.

use crate::acl::{Grants, Level};
use crate::files::{self, Content, Expect, OnConflict};
use crate::ops;
use crate::tree::{self, Item, Kind};
use bytes::Bytes;
use dav_server::DavHandler;
use dav_server::davpath::DavPath;
use dav_server::fs::{DavDirEntry, DavFile, DavFileSystem, DavMetaData, FsError, FsFuture, FsResult, FsStream, OpenOptions, ReadDirMeta};
use dav_server::ls::{DavLock, DavLockSystem, LsFuture};
use ferrum_kernel::{Ctx, Error, Kernel, Result, SiteRequest, SiteResponse};
use futures_util::StreamExt;
use serde_json::json;
use std::io::SeekFrom;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use uuid::Uuid;
use xmltree::Element;

/// The most entries one listing answers; a larger folder is `507 Insufficient Storage`, said in the docs.
const MOST_ENTRIES: i64 = 10_000;
/// The longest a lock lasts, and what it lasts when none is asked.
const LOCK_MAX: u64 = 3600;
const LOCK_DEFAULT: u64 = 1800;
const GROUPS: [&str; 3] = ["My Drive", "Team folders", "Shared with me"];
/// Names the operating systems make by themselves: refused, they carry on without them.
fn noise(name: &str) -> bool {
    name.starts_with("._") || matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini")
}

fn fs_err(e: Error) -> FsError {
    match e {
        Error::NotFound(_) => FsError::NotFound,
        Error::Forbidden(_) => FsError::Forbidden,
        Error::Conflict(_) => FsError::Exists,
        Error::Invalid(m) if m.contains("quota") => FsError::InsufficientStorage,
        Error::Invalid(m) if m.contains("larger than") || m.contains("too large") => FsError::TooLarge,
        _ => FsError::GeneralFailure,
    }
}

/// A path segment as the platform hands it (percent-encoded or not), as its name.
fn decoded(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        match (b[i], b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A name as an address: everything but letters, digits and `-_.~` percent-encoded.
fn encoded(s: &str) -> String {
    s.bytes().map(|c| if c.is_ascii_alphanumeric() || b"-_.~".contains(&c) { (c as char).to_string() } else { format!("%{c:02X}") }).collect()
}

/// Where a path leads.
#[derive(Clone)]
enum Node {
    Root,
    Group(usize),
    Item(Item),
}

#[derive(Clone)]
pub struct DriveFs {
    k: Arc<Kernel>,
    ctx: Ctx,
}

fn segments(path: &DavPath) -> Vec<String> {
    path.as_pathbuf().components().filter_map(|c| c.as_os_str().to_str().map(str::to_string)).filter(|s| s != "/").collect()
}

impl DriveFs {
    pub fn new(k: Arc<Kernel>, ctx: Ctx) -> DriveFs {
        DriveFs { k, ctx }
    }

    async fn child(&self, tx: &mut ferrum_kernel::Tx, g: &Grants, parent: &Item, name: &str) -> Result<Option<Item>> {
        for (kind, table, col) in [(Kind::Folder, "e_drive_folder", "parent"), (Kind::File, "e_drive_file", "folder")] {
            let id: Option<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select id from {table} where tenant_id = $1 and {col} = $2 and lower(name) = lower($3) and not trashed"
            )))
            .bind(self.ctx.tenant)
            .bind(parent.id)
            .bind(name)
            .fetch_optional(&mut **tx)
            .await?;
            if let Some(item) = match id {
                Some(id) => tree::load_kind(tx, self.ctx.tenant, kind, id, false).await?,
                None => None,
            } && item.level(g) >= Level::View
            {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    /// Items shared with the caller outside their own space, by the name they are listed under (a name taken twice gets
    /// ` (2)`, in the order of their ids).
    async fn shared(&self, tx: &mut ferrum_kernel::Tx, g: &Grants) -> Result<Vec<(String, Item)>> {
        let ids: Vec<Uuid> = g.shared.keys().copied().collect();
        let mut items = tree::load_many(tx, self.ctx.tenant, Kind::File, &ids).await?;
        items.extend(tree::load_many(tx, self.ctx.tenant, Kind::Folder, &ids).await?);
        let items: Vec<Item> = tree::keep_live(tx, self.ctx.tenant, items).await?;
        let mut items: Vec<Item> = items.into_iter().filter(|i| i.owner.as_deref() != Some(g.email.as_str())).collect();
        items.sort_by_key(|i| i.id);
        let mut seen: std::collections::HashMap<String, u32> = Default::default();
        Ok(items
            .into_iter()
            .map(|i| {
                let n = seen.entry(i.name.to_lowercase()).or_insert(0);
                *n += 1;
                (if *n == 1 { i.name.clone() } else { crate::content::numbered(&i.name, *n, i.kind == Kind::Folder) }, i)
            })
            .collect())
    }

    async fn teams(&self, tx: &mut ferrum_kernel::Tx, g: &Grants) -> Result<Vec<Item>> {
        let ids: Vec<Uuid> = sqlx::query_scalar("select id from e_drive_folder where tenant_id = $1 and is_team and not trashed order by lower(name)")
            .bind(self.ctx.tenant)
            .fetch_all(&mut **tx)
            .await?;
        Ok(tree::load_many(tx, self.ctx.tenant, Kind::Folder, &ids).await?.into_iter().filter(|i| i.level(g) >= Level::View).collect())
    }

    async fn resolve(&self, tx: &mut ferrum_kernel::Tx, g: &Grants, segs: &[String]) -> Result<Option<Node>> {
        let Some(first) = segs.first() else { return Ok(Some(Node::Root)) };
        let Some(group) = GROUPS.iter().position(|n| n.eq_ignore_ascii_case(first)) else { return Ok(None) };
        let rest = &segs[1..];
        let (mut at, rest): (Item, &[String]) = match group {
            0 => {
                let Some(space) = tree::space_of(tx, self.ctx.tenant, &g.email).await? else { return Ok(None) };
                (tree::load_kind(tx, self.ctx.tenant, Kind::Folder, space.root, false).await?.ok_or_else(tree::missing)?, rest)
            }
            1 => {
                let Some(name) = rest.first() else { return Ok(Some(Node::Group(1))) };
                match self.teams(tx, g).await?.into_iter().find(|t| t.name.eq_ignore_ascii_case(name)) {
                    Some(t) => (t, &rest[1..]),
                    None => return Ok(None),
                }
            }
            _ => {
                let Some(name) = rest.first() else { return Ok(Some(Node::Group(2))) };
                match self.shared(tx, g).await?.into_iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                    Some((_, i)) => (i, &rest[1..]),
                    None => return Ok(None),
                }
            }
        };
        if rest.is_empty() && group == 0 {
            return Ok(Some(Node::Item(at)));
        }
        for name in rest {
            if at.kind != Kind::Folder {
                return Ok(None);
            }
            match self.child(tx, g, &at, name).await? {
                Some(next) => at = next,
                None => return Ok(None),
            }
        }
        Ok(Some(Node::Item(at)))
    }

    async fn open_tx(&self) -> Result<(ferrum_kernel::Tx, Grants)> {
        let mut tx = self.k.db.tenant_tx(self.ctx.tenant).await?;
        let g = Grants::load(&mut tx, &self.ctx).await?;
        Ok((tx, g))
    }

    async fn node(&self, path: &DavPath) -> FsResult<(ferrum_kernel::Tx, Grants, Node)> {
        let (mut tx, g) = self.open_tx().await.map_err(fs_err)?;
        let node = self.resolve(&mut tx, &g, &segments(path)).await.map_err(fs_err)?.ok_or(FsError::NotFound)?;
        Ok((tx, g, node))
    }

    /// Runs one of Drive's own operations (`rename`, `move`, `copy`, `trash`) as the person: what an action does.
    async fn run(&self, action: &str, params: serde_json::Value) -> FsResult<()> {
        let space = tree::ensure_space(&self.k, &self.ctx).await.map_err(fs_err)?;
        let mut tx = self.k.db.tenant_tx(self.ctx.tenant).await.map_err(|e| fs_err(e.into()))?;
        ops::run(&self.k, &self.ctx, &mut tx, &space, action, &params).await.map_err(fs_err)?;
        tx.commit().await.map_err(|e| fs_err(e.into()))
    }
}

#[derive(Debug, Clone)]
struct Meta {
    len: u64,
    modified: SystemTime,
    dir: bool,
    etag: Option<String>,
}

impl DavMetaData for Meta {
    fn len(&self) -> u64 {
        self.len
    }
    fn modified(&self) -> FsResult<SystemTime> {
        Ok(self.modified)
    }
    fn is_dir(&self) -> bool {
        self.dir
    }
    fn is_symlink(&self) -> bool {
        false
    }
    fn etag(&self) -> Option<String> {
        self.etag.clone()
    }
}

fn meta_of(node: &Node) -> Meta {
    match node {
        Node::Root | Node::Group(_) => Meta { len: 0, modified: SystemTime::UNIX_EPOCH, dir: true, etag: None },
        Node::Item(i) => Meta {
            len: if i.kind == Kind::File { i.size.max(0) as u64 } else { 0 },
            modified: i.modified_at.into(),
            dir: i.kind == Kind::Folder,
            // A file's tag is its digest; a folder's, when it last changed.
            etag: Some(i.sha256.clone().unwrap_or_else(|| i.modified_at.timestamp_millis().to_string())),
        },
    }
}

struct Entry(String, Meta);

impl DavDirEntry for Entry {
    fn name(&self) -> Vec<u8> {
        self.0.clone().into_bytes()
    }
    fn metadata(&self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let m = self.1.clone();
        Box::pin(async move { Ok(Box::new(m) as Box<dyn DavMetaData>) })
    }
}

impl DavFileSystem for DriveFs {
    fn open<'a>(&'a self, path: &'a DavPath, options: OpenOptions) -> FsFuture<'a, Box<dyn DavFile>> {
        Box::pin(async move {
            let segs = segments(path);
            let (mut tx, g) = self.open_tx().await.map_err(fs_err)?;
            let existing = self.resolve(&mut tx, &g, &segs).await.map_err(fs_err)?;
            if !options.write {
                // Reads of a file's bytes go through Drive's own download (`handle`); a library read is for the rest.
                let Some(Node::Item(item)) = existing else { return Err(FsError::NotFound) };
                let d = files::prepare_download(&mut tx, &self.ctx, &g, item.id, None).await.map_err(fs_err)?;
                drop(tx);
                let data = files::read(&self.k, &self.ctx, d.object).await.map_err(fs_err)?;
                return Ok(Box::new(Reading { data, at: 0, meta: meta_of(&Node::Item(d.file)) }) as Box<dyn DavFile>);
            }
            let name = segs.last().cloned().ok_or(FsError::Forbidden)?;
            if noise(&name) {
                return Err(FsError::Forbidden);
            }
            let (parent_node, file) = match existing {
                Some(Node::Item(i)) if i.kind == Kind::File => {
                    if options.create_new {
                        return Err(FsError::Exists);
                    }
                    (None, Some(i))
                }
                Some(_) => return Err(FsError::Forbidden),
                None => {
                    if !(options.create || options.create_new) {
                        return Err(FsError::NotFound);
                    }
                    match self.resolve(&mut tx, &g, &segs[..segs.len() - 1]).await.map_err(fs_err)? {
                        Some(Node::Item(p)) if p.kind == Kind::Folder => (Some(p), None),
                        _ => return Err(FsError::NotFound),
                    }
                }
            };
            Ok(Box::new(Writing {
                fs: self.clone(),
                parent: parent_node.map(|p| p.id),
                file: file.map(|f| f.id),
                name,
                data: Vec::new(),
                most: crate::site::max_file_bytes(),
            }) as Box<dyn DavFile>)
        })
    }

    fn read_dir<'a>(&'a self, path: &'a DavPath, _meta: ReadDirMeta) -> FsFuture<'a, FsStream<Box<dyn DavDirEntry>>> {
        Box::pin(async move {
            let (mut tx, g, node) = self.node(path).await?;
            let mut out: Vec<Box<dyn DavDirEntry>> = Vec::new();
            let entry = |name: String, node: &Node| Box::new(Entry(name, meta_of(node))) as Box<dyn DavDirEntry>;
            match &node {
                Node::Root => {
                    for n in GROUPS {
                        out.push(entry(n.to_string(), &Node::Group(0)));
                    }
                }
                Node::Group(1) => {
                    for t in self.teams(&mut tx, &g).await.map_err(fs_err)? {
                        out.push(entry(t.name.clone(), &Node::Item(t)));
                    }
                }
                Node::Group(_) => {
                    for (name, i) in self.shared(&mut tx, &g).await.map_err(fs_err)? {
                        out.push(entry(name, &Node::Item(i)));
                    }
                }
                Node::Item(folder) if folder.kind == Kind::Folder => {
                    let ids: Vec<(Uuid, bool)> = sqlx::query_as(
                        "(select id, true from e_drive_folder where tenant_id = $1 and parent = $2 and not trashed limit $3) \
                         union all (select id, false from e_drive_file where tenant_id = $1 and folder = $2 and not trashed limit $3)",
                    )
                    .bind(self.ctx.tenant)
                    .bind(folder.id)
                    .bind(MOST_ENTRIES + 1)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(|e| fs_err(e.into()))?;
                    if ids.len() as i64 > MOST_ENTRIES {
                        return Err(FsError::InsufficientStorage);
                    }
                    for (id, is_folder) in ids {
                        let kind = if is_folder { Kind::Folder } else { Kind::File };
                        if let Some(i) = tree::load_kind(&mut tx, self.ctx.tenant, kind, id, false).await.map_err(fs_err)?
                            && i.level(&g) >= Level::View
                        {
                            out.push(entry(i.name.clone(), &Node::Item(i)));
                        }
                    }
                }
                Node::Item(_) => return Err(FsError::Forbidden),
            }
            Ok(Box::pin(futures_util::stream::iter(out.into_iter().map(Ok))) as FsStream<Box<dyn DavDirEntry>>)
        })
    }

    fn metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        Box::pin(async move {
            let (_, _, node) = self.node(path).await?;
            Ok(Box::new(meta_of(&node)) as Box<dyn DavMetaData>)
        })
    }

    fn symlink_metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        self.metadata(path)
    }

    fn create_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let segs = segments(path);
            let name = segs.last().cloned().ok_or(FsError::Forbidden)?;
            if noise(&name) {
                return Err(FsError::Forbidden);
            }
            let (mut tx, g) = self.open_tx().await.map_err(fs_err)?;
            if self.resolve(&mut tx, &g, &segs).await.map_err(fs_err)?.is_some() {
                return Err(FsError::Exists);
            }
            let Some(Node::Item(parent)) = self.resolve(&mut tx, &g, &segs[..segs.len() - 1]).await.map_err(fs_err)? else { return Err(FsError::NotFound) };
            drop(tx);
            self.run("create_folder", json!({"parent": parent.id, "name": name, "on_conflict": "fail"})).await
        })
    }

    /// DELETE goes to Drive's trash (recoverable there); a held or retained item may still be trashed.
    fn remove_file<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let (_, _, node) = self.node(path).await?;
            let Node::Item(item) = node else { return Err(FsError::Forbidden) };
            self.run("trash", json!({"item": item.id})).await
        })
    }

    fn remove_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        self.remove_file(path)
    }

    /// MOVE: a new name in the same folder is a rename; another folder is a move (Manage across spaces, as `move` asks).
    fn rename<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let (_, _, node) = self.node(from).await?;
            let Node::Item(item) = node else { return Err(FsError::Forbidden) };
            let target = segments(to);
            let name = target.last().cloned().ok_or(FsError::Forbidden)?;
            if noise(&name) {
                return Err(FsError::Forbidden);
            }
            let (mut tx, g) = self.open_tx().await.map_err(fs_err)?;
            let Some(Node::Item(parent)) = self.resolve(&mut tx, &g, &target[..target.len() - 1]).await.map_err(fs_err)? else { return Err(FsError::NotFound) };
            drop(tx);
            if item.parent != Some(parent.id) {
                self.run("move", json!({"item": item.id, "to": parent.id})).await?;
            }
            if item.name != name {
                self.run("rename", json!({"item": item.id, "name": name})).await?;
            }
            Ok(())
        })
    }

    fn copy<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let (_, _, node) = self.node(from).await?;
            let Node::Item(item) = node else { return Err(FsError::Forbidden) };
            let target = segments(to);
            let name = target.last().cloned().ok_or(FsError::Forbidden)?;
            let (mut tx, g) = self.open_tx().await.map_err(fs_err)?;
            let Some(Node::Item(parent)) = self.resolve(&mut tx, &g, &target[..target.len() - 1]).await.map_err(fs_err)? else { return Err(FsError::NotFound) };
            drop(tx);
            self.run("copy", json!({"item": item.id, "to": parent.id, "name": name})).await
        })
    }
}

/// A file read through the library (its own downloads are served by Drive, with ranges).
#[derive(Debug)]
struct Reading {
    data: Vec<u8>,
    at: usize,
    meta: Meta,
}

impl DavFile for Reading {
    fn metadata(&mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let m = self.meta.clone();
        Box::pin(async move { Ok(Box::new(m) as Box<dyn DavMetaData>) })
    }
    fn write_buf(&mut self, _buf: Box<dyn bytes::Buf + Send>) -> FsFuture<'_, ()> {
        Box::pin(async { Err(FsError::Forbidden) })
    }
    fn write_bytes(&mut self, _buf: Bytes) -> FsFuture<'_, ()> {
        Box::pin(async { Err(FsError::Forbidden) })
    }
    fn read_bytes(&mut self, count: usize) -> FsFuture<'_, Bytes> {
        let end = (self.at + count).min(self.data.len());
        let out = Bytes::copy_from_slice(&self.data[self.at..end]);
        self.at = end;
        Box::pin(async move { Ok(out) })
    }
    fn seek(&mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        let to = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::Current(n) => self.at as i64 + n,
            SeekFrom::End(n) => self.data.len() as i64 + n,
        };
        self.at = to.clamp(0, self.data.len() as i64) as usize;
        let at = self.at as u64;
        Box::pin(async move { Ok(at) })
    }
    fn flush(&mut self) -> FsFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// A file being written: the body is held until the request ends (`flush`), then stored as the actions store it, in one
/// transaction: a new file in its folder (a taken name is refused), or a new version (refused while someone else
/// has it checked out or locked).
struct Writing {
    fs: DriveFs,
    parent: Option<Uuid>,
    file: Option<Uuid>,
    name: String,
    data: Vec<u8>,
    most: usize,
}

impl std::fmt::Debug for Writing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Writing({})", self.name)
    }
}

impl DavFile for Writing {
    fn metadata(&mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let m = Meta { len: self.data.len() as u64, modified: SystemTime::now(), dir: false, etag: None };
        Box::pin(async move { Ok(Box::new(m) as Box<dyn DavMetaData>) })
    }
    fn write_buf(&mut self, mut buf: Box<dyn bytes::Buf + Send>) -> FsFuture<'_, ()> {
        while buf.has_remaining() {
            let chunk = buf.chunk().to_vec();
            buf.advance(chunk.len());
            if self.data.len() + chunk.len() > self.most {
                return Box::pin(async { Err(FsError::TooLarge) });
            }
            self.data.extend(chunk);
        }
        Box::pin(async { Ok(()) })
    }
    fn write_bytes(&mut self, buf: Bytes) -> FsFuture<'_, ()> {
        if self.data.len() + buf.len() > self.most {
            return Box::pin(async { Err(FsError::TooLarge) });
        }
        self.data.extend_from_slice(&buf);
        Box::pin(async { Ok(()) })
    }
    fn read_bytes(&mut self, _count: usize) -> FsFuture<'_, Bytes> {
        Box::pin(async { Err(FsError::Forbidden) })
    }
    fn seek(&mut self, _pos: SeekFrom) -> FsFuture<'_, u64> {
        Box::pin(async { Err(FsError::NotImplemented) })
    }
    fn flush(&mut self) -> FsFuture<'_, ()> {
        Box::pin(async move {
            let (k, ctx) = (&self.fs.k, &self.fs.ctx);
            let c = Content::new(&self.name, &self.data);
            let mut tx = k.db.tenant_tx(ctx.tenant).await.map_err(|e| fs_err(e.into()))?;
            let g = Grants::load(&mut tx, ctx).await.map_err(fs_err)?;
            let done = match (self.file, self.parent) {
                (Some(file), _) => {
                    // The person's own lock is presented for them: a PUT under a lock they took is theirs to make.
                    let lock: Option<String> = sqlx::query_scalar(
                        "select lock from drive_wopi_lock where tenant_id = $1 and file = $2 and expires_at > now() and holder = $3 and lock like 'dav:%'",
                    )
                    .bind(ctx.tenant)
                    .bind(file)
                    .bind(files::actor(ctx))
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| fs_err(e.into()))?;
                    files::upload_version(k, ctx, &mut tx, &g, file, &c, Some("Saved over WebDAV"), false, Expect { lock: lock.as_deref(), base: None }).await
                }
                (None, Some(folder)) => files::upload(k, ctx, &mut tx, &g, folder, &c, OnConflict::Fail, Some("Uploaded over WebDAV")).await,
                (None, None) => return Err(FsError::GeneralFailure),
            };
            done.map_err(fs_err)?;
            tx.commit().await.map_err(|e| fs_err(e.into()))
        })
    }
}

/// Locks, kept in `drive_wopi_lock` (one row a file): the online editor, the browser editors and WebDAV exclude each
/// other through that one row. An exclusive write lock on a file only; a lock on a name that is not there yet (Office's
/// "create") makes the empty file first.
#[derive(Clone, Debug)]
pub struct DriveLocks {
    fs: DriveFsRef,
}

#[derive(Clone)]
struct DriveFsRef(DriveFs);

impl std::fmt::Debug for DriveFsRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DriveFs")
    }
}

impl DriveLocks {
    pub fn new(fs: DriveFs) -> DriveLocks {
        DriveLocks { fs: DriveFsRef(fs) }
    }

    fn lock_of(path: &DavPath, token: String, principal: Option<String>, secs: u64, deep: bool) -> DavLock {
        DavLock {
            token,
            path: Box::new(path.clone()),
            principal,
            owner: None,
            timeout_at: Some(SystemTime::now() + Duration::from_secs(secs)),
            timeout: Some(Duration::from_secs(secs)),
            shared: false,
            deep,
        }
    }

    /// The file at `path` (made empty first when the name is free and `make` is set).
    async fn file_at(&self, path: &DavPath, make: bool) -> FsResult<Option<Uuid>> {
        let fs = &self.fs.0;
        let segs = segments(path);
        let (mut tx, g) = fs.open_tx().await.map_err(fs_err)?;
        match fs.resolve(&mut tx, &g, &segs).await.map_err(fs_err)? {
            Some(Node::Item(i)) if i.kind == Kind::File => return Ok(Some(i.id)),
            Some(_) => return Ok(None),
            None => {}
        }
        let name = segs.last().cloned().ok_or(FsError::Forbidden)?;
        if !make || noise(&name) {
            return Ok(None);
        }
        let Some(Node::Item(parent)) = fs.resolve(&mut tx, &g, &segs[..segs.len() - 1]).await.map_err(fs_err)? else { return Ok(None) };
        let made = files::upload(&fs.k, &fs.ctx, &mut tx, &g, parent.id, &Content::new(&name, b""), OnConflict::Fail, Some("Made by a WebDAV lock"))
            .await
            .map_err(fs_err)?;
        tx.commit().await.map_err(|e| fs_err(e.into()))?;
        Ok(made["id"].as_str().and_then(|s| s.parse().ok()))
    }

    async fn live(&self, file: Uuid) -> Option<(String, Option<String>, SystemTime)> {
        let fs = &self.fs.0;
        let mut tx = fs.k.db.tenant_tx(fs.ctx.tenant).await.ok()?;
        let row: Option<(String, Option<String>, f64)> = sqlx::query_as(
            "select lock, holder, extract(epoch from expires_at)::float8 from drive_wopi_lock where tenant_id = $1 and file = $2 and expires_at > now()",
        )
        .bind(fs.ctx.tenant)
        .bind(file)
        .fetch_optional(&mut *tx)
        .await
        .ok()?;
        row.map(|(l, h, at)| (l, h, SystemTime::UNIX_EPOCH + Duration::from_secs_f64(at.max(0.0))))
    }
}

impl DavLockSystem for DriveLocks {
    fn lock(
        &self,
        path: &DavPath,
        principal: Option<&str>,
        _owner: Option<&Element>,
        timeout: Option<Duration>,
        shared: bool,
        deep: bool,
    ) -> LsFuture<'_, std::result::Result<DavLock, DavLock>> {
        let (path, principal) = (path.clone(), principal.map(str::to_string));
        Box::pin(async move {
            let secs = timeout.map_or(LOCK_DEFAULT, |t| t.as_secs()).clamp(1, LOCK_MAX);
            let refuse = |token: &str| Err(Self::lock_of(&path, token.into(), None, secs, deep));
            // Shared locks and locks on collections are not offered.
            if shared {
                return refuse("shared");
            }
            let Ok(Some(file)) = self.file_at(&path, true).await else { return refuse("collection") };
            let fs = &self.fs.0;
            let token = format!("opaquelocktoken:{}", Uuid::now_v7());
            let Ok(mut tx) = fs.k.db.tenant_tx(fs.ctx.tenant).await else { return refuse("unavailable") };
            let taken: Option<String> = sqlx::query_scalar(
                "insert into drive_wopi_lock (tenant_id, file, lock, holder, expires_at) values ($1, $2, $3, $4, now() + make_interval(secs => $5)) \
                 on conflict (tenant_id, file) do update set lock = excluded.lock, holder = excluded.holder, expires_at = excluded.expires_at \
                 where drive_wopi_lock.expires_at <= now() returning lock",
            )
            .bind(fs.ctx.tenant)
            .bind(file)
            .bind(format!("dav:{token}"))
            .bind(files::actor(&fs.ctx))
            .bind(secs as f64)
            .fetch_optional(&mut *tx)
            .await
            .unwrap_or(None);
            if taken.is_none() {
                drop(tx);
                // Someone else's live lock: it is what the refusal shows.
                let (l, holder, _) = self.live(file).await.unwrap_or(("busy".into(), None, SystemTime::now()));
                return Err(Self::lock_of(&path, l.trim_start_matches("dav:").to_string(), holder, secs, deep));
            }
            if tx.commit().await.is_err() {
                return refuse("unavailable");
            }
            Ok(Self::lock_of(&path, token, principal, secs, deep))
        })
    }

    fn unlock(&self, path: &DavPath, token: &str) -> LsFuture<'_, std::result::Result<(), ()>> {
        let (path, token) = (path.clone(), token.to_string());
        Box::pin(async move {
            let Ok(Some(file)) = self.file_at(&path, false).await else { return Err(()) };
            let fs = &self.fs.0;
            let Ok(mut tx) = fs.k.db.tenant_tx(fs.ctx.tenant).await else { return Err(()) };
            let gone = sqlx::query("delete from drive_wopi_lock where tenant_id = $1 and file = $2 and lock = $3")
                .bind(fs.ctx.tenant)
                .bind(file)
                .bind(format!("dav:{token}"))
                .execute(&mut *tx)
                .await;
            match gone {
                Ok(r) if r.rows_affected() == 1 && tx.commit().await.is_ok() => Ok(()),
                _ => Err(()),
            }
        })
    }

    fn refresh(&self, path: &DavPath, token: &str, timeout: Option<Duration>) -> LsFuture<'_, std::result::Result<DavLock, ()>> {
        let (path, token) = (path.clone(), token.to_string());
        Box::pin(async move {
            let secs = timeout.map_or(LOCK_DEFAULT, |t| t.as_secs()).clamp(1, LOCK_MAX);
            let Ok(Some(file)) = self.file_at(&path, false).await else { return Err(()) };
            let fs = &self.fs.0;
            let Ok(mut tx) = fs.k.db.tenant_tx(fs.ctx.tenant).await else { return Err(()) };
            let done = sqlx::query(
                "update drive_wopi_lock set expires_at = now() + make_interval(secs => $4) where tenant_id = $1 and file = $2 and lock = $3 and expires_at > now()",
            )
            .bind(fs.ctx.tenant)
            .bind(file)
            .bind(format!("dav:{token}"))
            .bind(secs as f64)
            .execute(&mut *tx)
            .await;
            match done {
                Ok(r) if r.rows_affected() == 1 && tx.commit().await.is_ok() => Ok(Self::lock_of(&path, token, files::actor(&fs.ctx), secs, false)),
                _ => Err(()),
            }
        })
    }

    fn check(
        &self,
        path: &DavPath,
        principal: Option<&str>,
        ignore_principal: bool,
        _deep: bool,
        submitted_tokens: &[String],
    ) -> LsFuture<'_, std::result::Result<(), DavLock>> {
        let (path, principal, tokens) = (path.clone(), principal.map(str::to_string), submitted_tokens.to_vec());
        Box::pin(async move {
            let Ok(Some(file)) = self.file_at(&path, false).await else { return Ok(()) };
            let Some((lock, holder, _)) = self.live(file).await else { return Ok(()) };
            let token = lock.trim_start_matches("dav:");
            // A lock of the editors (not a `dav:` one) is the editors': a write waits, as it does for every other way in.
            let mine = lock.starts_with("dav:") && tokens.iter().any(|t| t == token) && (ignore_principal || holder == principal);
            if mine { Ok(()) } else { Err(Self::lock_of(&path, token.to_string(), holder, LOCK_DEFAULT, false)) }
        })
    }

    fn discover(&self, path: &DavPath) -> LsFuture<'_, Vec<DavLock>> {
        let path = path.clone();
        Box::pin(async move {
            let Ok(Some(file)) = self.file_at(&path, false).await else { return vec![] };
            match self.live(file).await {
                Some((lock, holder, _)) if lock.starts_with("dav:") => {
                    vec![Self::lock_of(&path, lock.trim_start_matches("dav:").to_string(), holder, LOCK_DEFAULT, false)]
                }
                _ => vec![],
            }
        })
    }

    fn delete(&self, path: &DavPath) -> LsFuture<'_, std::result::Result<(), ()>> {
        let path = path.clone();
        Box::pin(async move {
            let Ok(Some(file)) = self.file_at(&path, false).await else { return Ok(()) };
            let fs = &self.fs.0;
            let Ok(mut tx) = fs.k.db.tenant_tx(fs.ctx.tenant).await else { return Err(()) };
            let _ = sqlx::query("delete from drive_wopi_lock where tenant_id = $1 and file = $2 and lock like 'dav:%'")
                .bind(fs.ctx.tenant)
                .bind(file)
                .execute(&mut *tx)
                .await;
            tx.commit().await.map_err(|_| ())
        })
    }
}

/// `dav/...` of Drive's site: the request, as the person, to the library, or (a file's GET and HEAD) to Drive's own
/// download. `Depth: infinity` listings are refused before anything is read.
pub async fn handle(k: &Kernel, ctx: &Ctx, req: &SiteRequest, rest: &[&str]) -> Result<SiteResponse> {
    let header = |n: &str| req.headers.get(n).and_then(|v| v.as_str()).map(str::to_string);
    if req.method == "PROPFIND" && header("depth").is_some_and(|d| d.eq_ignore_ascii_case("infinity")) {
        return Ok(SiteResponse::text(
            403,
            "application/xml",
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:error xmlns:D=\"DAV:\"><D:propfind-finite-depth/></D:error>",
        ));
    }
    let fs = DriveFs::new(k.shared(), ctx.clone());
    if matches!(req.method.as_str(), "GET" | "HEAD") && !rest.is_empty() {
        let segs: Vec<String> = rest.iter().map(|s| decoded(s)).collect();
        let (mut tx, g) = fs.open_tx().await?;
        if let Some(Node::Item(item)) = fs.resolve(&mut tx, &g, &segs).await?
            && item.kind == Kind::File
        {
            let d = files::prepare_download(&mut tx, ctx, &g, item.id, None).await?;
            files::logged(&mut tx, ctx, &d).await?;
            tx.commit().await?;
            let etag = format!("\"{}\"", d.sha256.clone().unwrap_or_default());
            if header("if-none-match").is_some_and(|m| m == etag) {
                return Ok(SiteResponse { status: 304, content_type: "text/plain".into(), headers: vec![("etag".into(), etag)], body: vec![] });
            }
            let mut headers = vec![
                ("etag".to_string(), etag),
                ("last-modified".into(), d.file.modified_at.to_rfc2822()),
                ("x-content-type-options".into(), "nosniff".into()),
                ("content-disposition".into(), crate::content::disposition(false, &d.file.name)),
            ];
            headers.push(("cache-control".into(), "private, no-store".into()));
            return Ok(SiteResponse::file(200, crate::content::served_type(&d.content_type), headers, d.object));
        }
    }
    let handler = DavHandler::builder()
        .filesystem(Box::new(fs.clone()))
        .locksystem(Box::new(DriveLocks::new(fs)))
        .strip_prefix("/api/dav/drive")
        .principal(files::actor(ctx).unwrap_or_default())
        .build_handler();
    let mut builder = http::Request::builder()
        .method(req.method.as_str())
        .uri(format!("/api/dav/drive/{}", rest.iter().map(|s| encoded(&decoded(s))).collect::<Vec<_>>().join("/")));
    for (name, v) in &req.headers {
        if let Some(v) = v.as_str() {
            builder = builder.header(name.as_str(), v);
        }
    }
    let request = builder.body(dav_server::body::Body::from(Bytes::from(req.body.clone()))).map_err(|e| Error::invalid(e.to_string()))?;
    let response = handler.handle(request).await;
    let (parts, mut body) = response.into_parts();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.map_err(Error::internal)?);
    }
    let content_type = parts.headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/octet-stream").to_string();
    let headers = parts.headers.iter().filter_map(|(n, v)| v.to_str().ok().map(|v| (n.as_str().to_string(), v.to_string()))).collect();
    Ok(SiteResponse { status: parts.status.as_u16(), content_type, headers, body: bytes })
}
