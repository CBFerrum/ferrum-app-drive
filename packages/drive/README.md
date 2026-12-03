# Drive package (`drive`)

Personal spaces, team folders, files with versions, sharing, public links, trash, quotas, search
and reports. Depends on `core`. Dates without a time (`modified_from`, `expires_at` given as
`YYYY-MM-DD`) are read in the workspace's time zone; instants are RFC 3339 UTC.

## Access model

A person's level on an item — **View** (open, download), **Comment** (also comment), **Edit** (also
upload, rename, move within the same space or team folder, trash, restore, check out) or **Manage**
(also share, publish links, delete for good, move to another space or team folder, break a
check-out) — is the highest of:

- their own space: Manage on everything in it;
- team folders they are a member of: Viewer, Commenter, Editor or Manager on everything inside;
- unexpired shares to them (by email) or to a role they hold, on the item or any folder above it.

Drive administrators — workspace administrators and roles that may read every Drive File through
the generic API (the **Drive Administrator** role) — manage everything. An action another app or an
automation runs for a person (the platform's gate, a configured action's effects) runs with that
person's own level, on their own space; only the system with no person behind it (upkeep) manages
everything.

Every item stores its enclosing folders (`ancestors`) and top folder (`root`), so levels are
computed per item and every list filters with one predicate built from the same grants. Access is
evaluated on every request: removing a share, an expiry passing or a role being taken away applies
to the next request.

**Nothing leaks through the platform.** Drive Folder, File, File Version, Share, Link, Activity,
Comment and Star records are readable through the generic records API (lists, search, exports,
link filters, titles, comments, tags, attachments, audit trails, MCP `search_records` /
`get_record`) by Drive administrators only, and nobody writes them there: every change goes
through Drive's actions (direct inserts, edits, imports and deletes are refused, administrators
included). Stored bytes are platform files attached to their Drive File and owned by no user, so
`/files/{id}` and the attachments API apply the same administrator-only rule and nobody can delete
a version's bytes behind Drive's back. Items a person may not see — missing ones, other people's,
trashed ones — all answer **404 `Drive item not found`**; visible items with too low a level answer
**403**. Breadcrumbs, paths, share lists and team member lists never name a folder above the first
one the person may see.

## Roles

| Role | Can |
|---|---|
| Drive User | read and create their own **Drive Space** (`if_owner`), read **Drive Settings**; everything else through actions on their space |
| Drive Administrator | Drive Settings; read, create and change every Drive Space (quotas); read and export every folder, file, version, share, link, activity and comment; create team folders, set their quotas, trash them; run the reports; Manage on every item |

## Entities

| Entity | Kind | Holds |
|---|---|---|
| **DriveSettings** | settings | `max_upload_mb` (1–1024, default 25; the server's `FERRUM_DRIVE_MAX_FILE_MB` caps it), `user_quota_mb` (default 5120; 0 = unlimited), `team_quota_mb` (default 51200), `trash_days` (default 30), `max_versions` (default 100; 0 = all), `allow_public_links` (default on), `max_link_days` (0 = links may never expire), `link_password_required` |
| **DriveSpace** | master | `owner` (email, unique), `full_name`, `quota_mb` (0 = unlimited), `used_bytes`, `root_folder` ("My Folders"). The anchor of every Drive action. Spaces cannot be deleted |
| **DriveFolder** | master | `name`, `parent`, `root`, `ancestors`, `is_team`, `owner` (personal trees; empty in team folders), `members` (**DriveTeamMember**: `member` email, `role` Viewer/Commenter/Editor/Manager — team folders), `quota_mb`, `used_bytes` (team folders), `colour`, `trashed`, `trashed_at`, `trashed_by` |
| **DriveFile** | master | `name` (unique per folder ignoring case, among items out of the trash), `folder`, `root`, `ancestors`, `owner`, `file_type`, `content_type` (from the bytes), `size`, `sha256`, `version_no`, `current_version`, `modified_at`, `modified_by`, `locked_by`, `locked_at` (check-out), `trashed`, `trashed_at`, `trashed_by` |
| **DriveFileVersion** | master | `file`, `version_no`, `stored_file` (the platform file), `size`, `sha256`, `content_type`, `author`, `comment` |
| **DriveShare** | master | `file` or `folder`; `email` or `role`; `permission` View/Comment/Edit/Manage; `expires_at`; `shared_by` |
| **DriveLink** | master | `file` or `folder`, `access` View/Download, `token_hash` (SHA-256), `password_hash` (Argon2id), `has_password`, `expires_at`, `max_downloads`, `download_count`, `revoked`, `revoked_at`, `revoked_by`, `shared_by`, `last_accessed_at` (hashes are hidden from everyone but workspace administrators); `belongs_to` Its Maker/The Workspace and `answerable` (who answers for a workspace link); `left_by`, `on_leaving` Stayed/Passed On/Stopped/Kept and `left_at`: whose leaving it went through and what became of it |
| **DriveActivity** | master | `file` / `folder`, `item_name`, `action`, `actor` (empty for public-link visitors and upkeep), `details` |
| **DriveComment** | master | `file`, `author`, `body` (≤ 4000 characters) |
| **DriveStar** | master | `email`, `file` / `folder` |

Quotas count every version of every file, trash included: a personal space pays for the items in
it (whoever uploaded them), a team folder for the items in it. Moving between spaces and team
folders moves the bytes with the item.

## Actions

Every operation is a document action on the caller's own Drive Space:
`POST /api/v1/DriveSpace/{space}/actions/{action}` with the parameters as the JSON body (MCP:
`run_action` with `entity: "DriveSpace"`). Find your space with `GET /api/v1/DriveSpace` (or
`search_records`); create it with an empty `POST /api/v1/DriveSpace` if you have none (opening
Drive through `GET /api/app/drive/space` does that too). The read-only actions are also
`GET /api/app/drive/{action}?…` with the same parameters.

**Item** (as returned): `{id, kind: "folder"|"file", name, parent, team (top folder id in team
folders), is_team, owner, size, content_type, file_type, version, sha256, modified_at,
modified_by, created_at, colour, locked_by, locked_at, trashed, trashed_at, permission, starred}`.
`limit`/`offset` page lists (offset ≤ 100000).

### Reading

| Action | Parameters → result |
|---|---|
| `list_folder` | `folder?` (default: your top folder), `sort?` name/modified/size/type, `order?` asc/desc, `limit?` (≤ 200, 50), `offset?` → `{folder, breadcrumbs: [{id, name}], items, total, folders, files}`; sub-folders first |
| `search` | `query?` (name contains, ≤ 100 characters; live documents also by their words), `live?` (only live documents), `type?` (`folder` or a file type), `owner?`, `modified_from?`, `modified_to?`, `folder?` (within), `sort?` modified/name/size, `limit?`, `offset?` → `{items (each with path; a document found by its words with a one-line `snippet`, the words between « and »), has_more}`; nothing in the trash; at least one criterion |
| `recent` | `limit?` (≤ 100, 20), `live?` → files you uploaded, changed or opened in the last 90 days that you can still see |
| `starred` | `live?` → your starred items you can still see |
| `shared_with_me` | `live?` → items shared with you or your roles (not your own), with `shared_by`, `share_expires_at` |
| `read_document` | `file` (a live document), `format?` markdown (default)/text/html, `version?` → `{file, name, version, format, content}`: as its editors left it, or that version |
| `list_trash` | `root?` (a top folder) → `{items, total}`: what was trashed itself and you may restore (Edit) |
| `usage` | → `{space: {id, owner, root, quota_bytes, used_bytes}, teams: [{id, name, quota_bytes, used_bytes, permission}], admin, limits: {max_upload_bytes, trash_days}}` (quota null = unlimited; `admin` when the caller administers Drive) |
| `item_info` | `item` → Item with `breadcrumbs`, `path`; files: `versions`, `comments`; folders: `folders`, `files` |
| `list_versions` | `file` → `{versions: [{id, version, size, sha256, content_type, author, comment, created_at, current}]}`, newest first |
| `download` | `file`, `version?` → `{name, version, content_type, size, sha256, content_base64, text}` (`text` for text files); up to 5 MB — larger files through `GET /files/{id}/content` |
| `list_shares` | `item` → `{owner, team: {id, name, members} \| null, shares: [{id, email, role, permission, expires_at, shared_by, created_at, inherited_from}]}` |
| `list_links` | `item` (Manage) → `{policy: {allow_public_links, max_link_days, link_password_required}, links: [{id, access, has_password, expires_at, max_downloads, download_count, revoked, shared_by, created_at, last_accessed_at, active, email, note, belongs_to, answerable, left_by, on_leaving, left_at}]}` — tokens are never shown again; `policy` is what the next link must meet |
| `activity` | `item`, `limit?` (≤ 200, 50) → `{activity: [{id, at, action, item_name, actor, file, folder, details}]}`; for a folder, everything inside it too |
| `list_comments` | `file` → `{comments: [{id, author, body, created_at, mine}]}` |
| `list_templates` | `kind?` (docx, xlsx, pptx, odt, ods, odp) → `{templates: [{id, kind, title, category, description, builtin, size}], manage}`: Drive's own first, then the workspace's; `manage` when you may add and delete them |

### Changing

| Action | Parameters → result (level needed) |
|---|---|
| `upload` | `name`, `content_base64` (standard or URL-safe, padding optional) or `text`, `folder?`, `on_conflict?` keep_both (default: `name (2)`) / replace (new version of the same-named file) / fail, `comment?` → Item (Edit on the folder) |
| `upload_version` | `file`, `content_base64` or `text`, `comment?` → Item (Edit; refused while someone else has it checked out, and for live documents) |
| `adopt` | `file` (a file you stored in the platform's file storage, such as an upload in parts with `POST /api/files/uploads`: yours and attached to nothing), `name`, `folder?`, `on_conflict?` and `comment?` as `upload` → Item, the stored file itself becoming the file or the new version (Edit on the folder; the size limit and the quota as `upload`). The page's `POST /adopt` runs it |
| `editor_lock` (hidden) | `file`, `lock` (a browser editor session's, as opening the editor gave it), `op` refresh / release → `{lock_seconds}` or `{released}` (Edit to refresh). The browser editors' `POST /editor/{file}/lock` runs it |
| `create_document` | `title?` (Untitled), `markdown?`, `folder?` → Item: a new live document from Markdown (Edit on the folder; a taken name gets a number) |
| `create_from_template` | `template` (an id from `list_templates`; Drive's own are names such as `budget`), `folder?`, `name?` (the template's title) → Item: a new Office file with the template's content (Edit on the folder; a taken name gets a number) |
| `save_as_template` | `file` (a docx, xlsx, pptx, odt, ods or odp file you may view, ≤ 25 MB), `title?` (the file's name), `category?`, `description?` → `{id, kind, title}` (Drive administrators; at most 200 per workspace) |
| `delete_template` | `template` → `{deleted}` (Drive administrators; Drive's own stay) |
| `append_to_document` | `file`, `markdown` → `{file, name, appended, change}` (Edit): added at the end of a live document as a change everyone with it open sees at once; its next version includes it |
| `create_folder` | `name`, `parent?`, `colour?`, `on_conflict?` keep_both/fail → Item (Edit) |
| `create_team_folder` | `name` (unique among team folders), `members?: [{member, role}]`, `quota_mb?`, `colour?` → `{folder, members}` (Drive administrators). `members` is a declared list of rows (`member`, `role`, at most 500): the gate, MCP and the API show and check it, and a row key it does not declare, a role outside the four or a row without its member is refused with nothing made |
| `add_team_member` / `remove_team_member` | `folder`, `member`, `role?` → `{folder, members}` (Manage on the team folder) |
| `set_team_quota` | `folder`, `quota_mb` → `{folder, quota_mb}` (Drive administrators) |
| `rename` | `item`, `name` → Item (Edit; team folders Manage); a taken name is **409** |
| `set_colour` | `folder`, `colour?` (`#abc` / `#aabbcc`; empty clears) → Item (Edit) |
| `move` | `item`, `to` (a folder) → Item (Edit on both; Manage on the item when `to` is in another space or team folder). Cycles, top folders and depth beyond 64 are **422**, a taken name **409** |
| `copy` | `item`, `to`, `name?` → the copy (View on the item, Edit on `to`): current versions (live documents as their editors left them), nothing in the trash, at most 1000 items and 1 GB; names avoid clashes |
| `trash` | `item` → Item (Edit; team folders: administrators; never your top folder) |
| `restore` | `item` → Item (Edit): back in place, renamed `name (2)` on a clash; items inside a trashed folder come back with it |
| `delete_forever` | `item` (in the trash) → `{deleted, freed_bytes}` (Manage): everything inside, every version, its stored files, shares, links, stars and comments |
| `empty_trash` | `root?` → `{deleted, freed_bytes, more, stayed}` (Manage; 200 items per call; what is under a legal hold or kept by a retention policy stays in the trash, and `stayed` counts it) |
| `check_out` | `file` → Item (Edit; not live documents) |
| `check_in` | `file`, `content_base64`/`text?` (a last version), `comment?`, `force?` → Item (the holder; Manage with `force` breaks someone else's check-out) |
| `transfer_ownership` | `item`, `to` (email), `keep_access?` (Edit, Comment, View, None) → Item: the item and everything in it become the other person's, counted in their quota (Manage access, and the owner or a Drive administrator; not in team folders) |
| `restore_version` | `file`, `version`, `in_place?`, `seen?` (with `in_place`: the `live_seen` that `list_versions` answered; a later change by anyone refuses the restore) → Item (Edit): the old content becomes the newest version; for a live document, a new document beside it, `Name (version N).fdoc`; with `in_place` (live documents only) the version becomes the document's own text for everyone who has it open, the text as it was is kept as a version "Before restoring version N", and `{file, name, restored_from, kept_as, unchanged}` is answered (`unchanged` when it already said that) |
| `share` | `item`, `email` or `role`, `permission?` (View), `expires_at?` → `{id, item, email, role, permission, expires_at}` (Manage); sharing again replaces the grant; the person is notified in the app and, with the Mail app, by email (the email names no item). An email outside the workspace (a guest): see below |
| `unshare` | `item`, `share?` / `email?` / `role?` → `{removed}` (Manage; anyone may remove their own share) |
| `create_link` | `item`, `access?` View/Download, `expires_at?`, `password?` (8–256 characters), `max_downloads?`, `note?` (280 characters, shown to whoever opens the link), `answerable?` (an active member who can manage the item: the link is then the workspace's and outlives its maker) → `{id, item, token, url, page, access, expires_at, has_password, max_downloads, note, belongs_to, answerable}` (Manage; within the workspace's link policy). `page` (`/app/s/{tenant}/{token}`) is the web app's page for the link; `url` its API |
| `revoke_link` | `link` → `{link, revoked}` (Manage on its item, even in the trash) |
| `star` / `unstar` | `item` → `{item, starred}` (View) |
| `add_comment` | `file`, `body`, `mentions?` (emails, a list or separated by commas), `reply_to?` (a comment starting a thread), `anchor?` (a live document's text, as JSON `{from, to}`), `quote?` → `{id, file, author, body}` (Comment) |
| `delete_comment` | `comment` → `{deleted}` (its author, or Manage) |

### For other apps

What an app that declares them in its `uses` (Ferrum docs/app-contract.md) may also ask and hear:

| Operation | Parameters → result |
|---|---|
| `drive.drive_file.facts` (hidden, read-only, on a file) | `version?` → `{file, name, file_type, content_type, size, sha256, version_no, trashed, stored_file, version}`: what the file is now, whatever its sharing; `stored_file` holds its current version; `version` (`{version_no, stored_file, size, sha256, content_type}`) is null when not asked for or no longer kept. Among people, Drive Administrators and administrators only |
| `drive.file_changed` (event, entity `DriveFile`) | `{file, version_no, sha256, size, content_type, file_type}`: the file has a new version, however it was made |
| `drive.files_removed` (event) | `{files}` (at most 500 ids an event): files deleted for good |

Errors: `not_found` (404 — missing, invisible and trashed alike), `forbidden` (403 — level too
low), `conflict` (409 — a taken name, a checked-out file, a team name), `validation_failed` (422 —
parameters, e.g. upload size), `invalid` (422 — cycles, top folders, depth, and
`storage quota exceeded: … uses X of Y MB and this needs Z more`).

## Endpoints

### Signed in — `/api/app/drive/…` (Drive users)

| Method & path | Request → response |
|---|---|
| `GET /space` | → `{id, owner, root_folder}`; creates your space on first use |
| `GET /{action}` | a read action above, parameters as query → its JSON |
| `GET /find` | query `q` (two characters or more), `limit?` (≤ 20, 8) → `{results: [{title, subtitle, url, icon, updated_at}]}`: files and folders by name, live documents also by their words, each with the address that opens it (`/open/DriveFile/{id}`, `/open/DriveFolder/{id}`). Drive's provider for the bar's search (`shell.search` in `app.yaml`) |
| `POST /upload` | query `name`, `folder?`, `on_conflict?`, `comment?`; body: the raw bytes (≤ the workspace limit, within the server's `FERRUM_DRIVE_MAX_FILE_MB`) → `201` Item |
| `POST /files/{id}/versions` | query `comment?`, `check_in=1?`; body: raw bytes → `201` Item |
| `POST /new` | query `kind` (`fdoc`, `docx`, `xlsx`, `pptx`, `odt`, `ods`, `odp`), `name?` (Untitled), `folder?` → `201` Item: an empty file for its editor; with `template` (as `create_from_template`; `kind` may be left out), a file with the template's content named after it |
| `GET /files/{id}/content` | query `version?`, `inline=1?` → the bytes. `inline` applies to PNG, JPEG, GIF, WebP, BMP, AVIF and PDF; everything else is `attachment`, and HTML, SVG, XML and JavaScript are sent as `application/octet-stream`. Headers: `Content-Disposition` (UTF-8 name), `X-Content-Type-Options: nosniff`, `Content-Security-Policy: … sandbox`, `Cache-Control: private, no-store`, `ETag` (SHA-256), `X-Drive-Version` |

Uploads are checked (name, access, size, quota) before any bytes are stored, stored holding no
database transaction, then committed under the folder's lock; a refused commit discards the bytes.

**Live documents** (`.fdoc`, type `application/vnd.ferrum.doc`, file type Document) are edited by
everyone who has them open at once, in the web app's editor (`/app/doc/{id}`), over the platform's
`/ws/docs/drive/{id}` (Ferrum's docs/plan/collaboration.md, C3). View and Comment access read one,
Edit and Manage change it; in the trash nobody opens it. The platform keeps the content while it is
edited and hands it back as a new version when its editors leave, or every ten minutes while they
type (author: the first of them; comment `Edited live` or `Edited live by N people`); content that
did not change adds no version. Its content is never replaced around the editor: new versions,
uploads that replace it and check-out are refused, and restoring a version makes a new document
beside it. Copies, downloads and the `download` action take the content as its editors left it,
not the last version.

People and AI agents also write and read documents in Markdown: `create_document`,
`read_document` and `append_to_document` (headings, paragraphs, bullet, numbered and task lists,
quotes, fenced code, rules and pipe tables; bold, italic, strikethrough, code and links to the web
or mail). Each document's words are kept for search whenever a version is written or something is
added, so `search` finds documents by what they say; upkeep keeps the words of documents made
before this, 20 a minute. `GET /files/{id}/content?format=html|pdf|txt` exports it (a page that runs
nothing; a PDF through the server's PDF renderer; its words), also of a `version`; the `download`
action answers its words as `text`. Deleting one for good also deletes its live content.

**Templates.** New documents, spreadsheets and presentations start blank or from a template. Drive
has its own, made when used: Word documents (Meeting notes, Project brief, Report, Letter, written
by the platform's Word writer from Markdown), Excel workbooks (Budget with its formulas and totals,
Expense report and Task tracker with drop-down lists) and PowerPoint presentations (Project update,
Team meeting: 16:9, a title slide and titled lists). A Drive administrator saves any Office file as
one of the workspace's templates (`DriveTemplate`, `save_as_template`): the template keeps a copy of
the file's current version, attached to its record, so later edits to the file change nothing and
whoever uses it needs no access to the file. Deleting a template deletes that copy; files made from
it stay. Templates are records Drive alone writes; administrators read them through the generic API.

**Guests.** Sharing with an email that is no user of the workspace makes a Download link for that
person alone (`email` on the link) and mails it to them: `{id, item, email, guest: true, permission:
"View", expires_at, mailed, page}`. The link page's address is built from the server's public
address (`PUBLIC_URL`); without the Mail app nothing is mailed and `page` carries the address to
send. It follows the workspace's link rules: refused while public links are off or need a password,
ending within `max_link_days` (by default at that limit). Guests can only be Viewers. Sharing with the
same person again revokes their previous link. A deactivated colleague's address is refused, not
made a guest. `list_links` shows each link's `email`; `revoke_link` removes a guest.

### Public — `/api/site/{tenant}/drive/…` (no sign-in)

A link's token and the editor server's access token are the right: these routes answer someone signed in to a site (a customer's session) exactly as they answer anyone.

| Method & path | Request → response |
|---|---|
| `GET /links/{token}` | query `folder?` (a folder inside a shared folder), `limit?` (≤ 200, 100), `offset?`; password-protected links need a grant (`X-Drive-Grant` header or `grant` query) → `{link: {access, expires_at, downloads_left, has_password, note}, item, folder?, breadcrumbs?, items?}` (names, sizes, types and dates only) |
| `POST /links/{token}/unlock` | `{password}` → `{grant, expires_at}` (one hour). Ten wrong passwords lock the link for 15 minutes (`429`) |
| `GET /links/{token}/content` | query `file?` (a file inside a shared folder), `inline=1?`, grant → the current version's bytes. View links serve only inline previews of images and PDFs; each delivery counts against `max_downloads`, claimed atomically. A live document is shown as a page (`inline=1`, any link) and downloads as `format=html`, `pdf` or `txt` (Download links; html unless asked) |

Unknown, malformed, revoked, expired and used-up tokens, trashed or deleted items, items outside the
shared folder, View links asked for a download and links while the workspace turned them off all
answer the same **404 `link not found`**; only a valid link without its password answers `401`.
Responses carry `Cache-Control: no-store`, `X-Robots-Tag: noindex, nofollow` and
`Referrer-Policy: no-referrer`; the server rate-limits every public address.

## Reports (Drive administrators)

`drive_storage_by_user`, `drive_storage_by_team` (quota, used, used %, files, all-version and trash
bytes), `drive_storage_by_type`, `drive_largest_files` (`limit` 50/100/500, `include_trash`),
`drive_shared_externally` (public links; `status` Active/All/Through Departures, the last the access
review of every link someone's leaving went through: whose it was, who answers for it, and what became
of it).

## When someone leaves

On `ferrum.user.deprovisioned`, beside the names `handover` moves (files and folders they own, team
membership): what they had checked out opens up, shares made to them end, and their successor gets
Manage on their own space. Each of their public links goes by whose it is, and says so (`left_by`,
`on_leaving`, `left_at`):

| The link | With a successor | With nobody taking over |
|---|---|---|
| Theirs (`belongs_to` Its Maker, and links made before 0.15) | Passed On: the successor's | Stopped, or Kept when Drive Settings' `links_after_leaving` is Keep |
| The workspace's, someone else answering for it | Stayed | Stayed |
| The workspace's, they answering for it (whoever made it) | Passed On: the successor answers for it | Stopped |

All of it is safe to repeat. A link passed on to a successor who cannot manage its item still works,
and whoever manages the item can turn it off.

## Keys

A link's grant (`{expiry}.v{n}.{mac}`) and an editor token (`{user}.{expiry}[.r].v{n}.{mac}`) are HMAC-SHA256 under keys
derived from Drive's own key in the platform's vault for their purpose (`link-grants`, `wopi-tokens`), from version `n`
of that key, made when needed and kept nowhere (`src/keys.rs`). One that names no version is refused like any other
malformed one. While the vault is closed, Drive neither signs nor checks them (`503`, "its keys are unavailable").

## Upkeep (every minute)

- Items in the trash longer than `trash_days` are deleted for good (50 per run, each in its own
  transaction, re-checked under lock, logged without an actor).
- Expired shares are removed (they grant nothing already) and noted in the item's activity.

## Known limits

- Deleting versions removes their platform file records, so no API can reach the bytes, but the
  platform gives apps no way to delete objects from its file store yet: the bytes stay in storage
  (their keys are logged) until it does.
- One upload is one request, held in memory while it is stored: at most the server's
  `FERRUM_DRIVE_MAX_FILE_MB` (32 MB unless raised, at most 1 GiB). `content_base64` through the
  generic API or MCP is also bound by that API's JSON body limit; use `POST /api/app/drive/upload`,
  or upload in parts to the platform's file storage and run `adopt`, for large files. Drive's other routes take at most 1 MB.
- Public links stay valid when the person who created them loses access (as in other drives):
  review an item's links with `list_links`.
- Role shares notify nobody; email notifications need the Mail app.


## What other apps call (File Result Requests)

An app that `depends: [drive]` declares `uses` of `drive.drive_derivative_request.create` and `.result` (`version: "^0.4"`).

- **create**: `{values: {source, kind, spec?, for_entity?, for_record?}}` through `Kernel::call_tx`, with a key. `source` is the
  platform's stored-file id (for a Drive file, `stored_file` of `drive.drive_file.facts`); `kind` is text, thumbnail, preview,
  pdf, image, poster, web_video, subtitles or ocr; `spec` is `{preset}` or `{width, height, fit, format, quality, crop}` for an
  image (sizes 64 to 3840 from a list), `{track}` for subtitles, none otherwise. `for_entity`/`for_record` are read from an app
  only: another record than the source's gets a copy tied to it. It answers the request record, `Done` at once when the result
  exists. Refused: not a file of the workspace (not found), held back by the scanner, a kind not made from that type, a file
  tied to no record with no `for_record`, more than 10,000 waiting.
- **result**: `{id}` answers `{state, file, text, truncated, note, facts}` (text for `text` and `ocr`, at most 200,000 characters).
- **event `drive.derivative_ready`**: `{request, kind, state: Done|Failed|Skipped, source, for_entity, for_record, result_file}`,
  once when the request goes from waiting to final; delivered at least once, so a reader keeps events whose `for_entity` is its
  own, reads `result`, and writes only if its record still names `source`.
