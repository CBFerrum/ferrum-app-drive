# Changelog

## 0.27.0

Needs the platform release with the file helpers, the scan states and `Kernel::replace_document`. Package `drive` 0.4.0
(new entities File Result Request and Image Preset; new action `set_focal_point`; every entity and action carries its agent classes).

- **Put a live document's version back where it is.** `restore_version` takes `in_place` and `seen` for a document edited
  live: the version becomes the document's text for everyone who has it open, as one change, and the text as it was is
  kept as a version ("Before restoring version N") in the same transaction. `list_versions` answers `live_seen`; if
  anyone typed since, the restore is refused and says so. The platform checks the right as the person.
- **Drive makes things from files.** Every stored version of a PDF, Office file, picture or text file gets its words
  (search finds files by what they say, for whoever may see them) and its thumbnail, made by a job in the platform's
  confined helper, never inside a request. Other apps, people and agents ask through a **File Result Request**
  (`drive.drive_derivative_request.create` and `.result`; the event `drive.derivative_ready`): text, thumbnail, preview,
  the PDF of an Office file, a picture in a size from a list or a named **Image Preset**, a video's poster, web copy and
  subtitles (an ffmpeg the operator names, run in the helpers' sandbox), the words of a scanned PDF (a Tika-compatible
  service). Once per version, kind and spec. Without the sandbox nothing is parsed and each result says so.
- **Pictures by address.** `files/{id}/thumbnail`, `/preview` and `/image/{spec}` serve what was made, for whoever may view
  the file; a picture's **focal point** (`set_focal_point`) centres its covers.
- **WebDAV.** `https://<host>/api/dav/drive/` with an app password of scope `dav`: My Drive, Shared with me and Team folders;
  writes are Drive's own operations (quota, names, locks, activity), delete goes to the trash, locks share one row with the
  editors'. The litmus suite is a manual check.
- **Screens.** Transfer ownership and Focal point in the item menu, Connect a drive and the administrator's links in the
  rail, an Office file's preview made on first open, a banner for a file the scanner held back, scanned and searchable
  lines in the details, the server's thumbnails in the grid.
- **Every entity, action and table says what an agent's call of it is** (money, decisions, what it destroys).

## 0.26.0

Needs the same platform as 0.25.0. Package `drive` 0.3.6 (a new entity and a new action).

- **Legal holds and retention policies are kept before anything is deleted.** An item under a legal hold (itself, a
  folder around it or, for a folder, anything inside it) is never deleted for good: `delete_forever` refuses it,
  `empty_trash` leaves it in the trash and says how many stayed, the purge of old trash selects only what may go (so a
  few held items cannot stop it), and no version of a held file is pruned. Trash, rename, move and new versions go on.
  A new **Retention Policy** (`DriveRetention`, Drive Administrator) keeps files for a minimum number of days after
  they were created (nothing deleted for good, no version pruned, until then; the longest policy over a file decides)
  and/or sends files untouched for some days to the trash (the shortest decides; held, checked-out and open files are
  left alone). The item's details say whether it is held and until when a policy keeps it.
- **Transfer ownership.** `transfer_ownership` gives an item and everything in it to another person of the workspace:
  it moves to the top of their space and counts in their quota; the giver keeps the access asked for (Edit by default,
  or Comment, View, None). The owner or a Drive administrator may; items in team folders, top folders, items open for
  editing and items in the trash are refused; a repeat answers the item unchanged.

## 0.25.0

Needs the same platform as 0.24.0. Package `drive` 0.3.5 (one declared parameter).

- **A team folder's members go through the gate.** `create_team_folder` declares `members` as a list of rows (`member`,
  `role`, at most 500), so another app, an agent over MCP or the API can start a team folder with its people instead of
  adding them one at a time. A row key it does not declare, a role outside Viewer, Commenter, Editor and Manager and a
  row without its member are refused before anything is made.
- **A signed-in customer opens a share link like anyone.** A person signed in to a site (a customer's session) was
  turned away from a public link and from the editor server's calls; the link's token is the right, so both now answer
  the same with and without a session. Everything else on the page's routes is still a Drive user's alone.

No database change, no interface change.

## 0.24.0

Needs the same platform as 0.23.0. Package `drive` 0.3.4 (two new actions).

- **`adopt`**: a file stored in the platform's file storage (an upload in parts: the caller's own, tied to nothing yet)
  becomes a Drive file in a folder, or with `replace` a new version of the same-named file, checked as an upload is
  (the name, Edit on the folder, the size limit, the quota). The page's large uploads run it, and another app or an
  agent runs it the same way.
- **`editor_lock`** (hidden): keeps a browser editor's hold on a file for another 30 minutes, or lets it go. The
  browser editors run it; the page's route does nothing else.

No database change. The page works as before.

## 0.23.0

Needs the same platform as 0.22.2. Package `drive` 0.3.3, so that an app using Drive's actions can ask for this.

- **Every action says what it takes, does and answers.** Each action of a Drive Space declares its parameters and
  carries a contract (what it does, what it answers, when it is done), so the platform's gate passes another app's or
  an agent's parameters to it and an agent can tell a read from a change. The reads (listing, search, recent, starred,
  shared with me, trash, usage, details, versions, shares, links, activity, comments, templates) run read-only. A share
  link's password is a secret parameter, and the call's receipt keeps no copy of the link's token and address: a
  repeated call does not give them again.
- Not through the gate yet: a new team folder's member list (the platform has no list parameter); through the gate a
  team folder starts empty and members are added one at a time.

No database change, no interface change.

## 0.22.2

Needs the same platform as 0.22.1. Package `drive` unchanged.

- **Fix: a retention rule could delete file versions behind Drive's back.** The platform accepted a delete rule on
  File Version (Drive declares no `retain` there), and the kernel let the system delete version rows: the stored
  bytes stayed, the space's usage stayed charged and the file lost its current version. The kernel now refuses every
  delete of a folder, a file or a version, the system's included ("Drive deletes its files itself; use Delete
  Forever"); a retention run counts those records as failed and goes on. Drive's own deletes (delete forever, the
  trash purge, version pruning) are its own SQL and work as before.

No database change, no interface change.

## 0.22.1

Needs the same platform as 0.22.0. No behaviour change: nothing runs the new code yet.

- **What Drive will make of files** (file services, slice D1): the words of a PDF and of Word, Excel, PowerPoint and
  OpenDocument files, a picture at a size turned as its camera says, a PDF's first page, the picture an Office file
  carries, and an image in a size, fit and format asked for, with the bounds every one keeps (pages, pixels, what an
  archive unpacks to). The engine that runs them in the platform's confined helper and keeps what they make comes with
  slice D2, once the platform has that helper.
- New dependencies: `lopdf`, `hayro`, `image`, `quick-xml` (the versions Sign, Contracts, DAM and Comms use).

No database change, no interface change.

## 0.22.0

Needs the same platform as 0.21.0. Package `drive` unchanged.

- **Save As from the online editor.** The editor's Save As, Save a copy and Export as write a new file beside the one
  open, in the same folder, for whoever may add files there (WOPI `PutRelativeFile`). A name the editor suggests is
  numbered when taken; a name it fixes is refused when taken unless it asks to overwrite, which adds a version to that
  file. The copy is charged to the folder's space or team folder like any upload, and the editor gets a token for the
  new file alone. `CheckFileInfo` offers Save As only to people with Edit on the folder, and a session opened to look
  makes no file. Tested against a stand-in editor server, not a real one.
- **Two people in one presentation.** The suite shows two people sharing the online editor's lock on a `.pptx`, each
  save a version in its saver's name, and a browser editor kept out meanwhile.

No database change, no interface change.

## 0.21.0

Needs the same platform as 0.20.1. Package `drive` 0.3.2.

- **What other apps may know of a file.** `drive.drive_file.facts`, a hidden read-only action on a file, answers what
  the file is now (its type, size, digest and version, whether it or a folder around it is in the trash), the stored
  file holding its current version and, when asked, one version's (null once it is no longer kept). An app declares it
  in its `uses`; among people only Drive Administrators and administrators may run it.
- **What other apps hear.** `drive.file_changed` (a file has a new version, however it was made: an upload, a restore,
  an editor's save) and `drive.files_removed` (files deleted for good, 500 ids an event at most) carry ids and facts,
  never a name or a person, and are written in the transaction of the change.
- **Item details through the gate.** `item_info` declares its one parameter (`item`) and is read-only, so another app
  can ask it for a person, who sees only what they may.

No database or interface change.

## 0.20.1

Needs the same platform as 0.20.0. Package `drive` 0.3.1, so that an app using Drive's actions can ask for this behaviour.

- **A call made for a person keeps to their access.** Another app's call through the platform's gate, and a configured
  action's effects, run Drive's actions as the system acting for a person, and Drive took that for an administrator:
  such a call reached every file, whatever was shared. It now runs with that person's own rights, on their own space;
  the system with nobody behind it (upkeep, someone leaving, public links) keeps its reach.

No database or interface change.

## 0.20.0

Needs Ferrum 0.4.0 (apps' upkeep runs one workspace at a time, on whichever replica is free).

- **Upkeep is one workspace's.** `maintenance(k, tenant)` empties the trash that is past its days, removes expired shares and does the other housekeeping for the workspace the platform hands it; the list of workspaces and the installation check are the platform's.

No database or interface change.

## 0.19.2

Needs the same platform as 0.19.1. Interface unchanged. Database change: the package's SQL is one file, `001_drive.sql`
(the editor lock, presence, access request, document words and document image tables; no more `002_office.sql`,
`004_collaboration.sql`, `005_documents.sql` and `006_doc_images.sql`). No installation was ever made from them: a
development database that applied the old files needs resetting. The suites run on today's platform.

## 0.19.1

Needs the same platform as 0.19.0. No database change. Interface only, `ui/dist` rebuilt with Ferrum-Frontend `06bd1a2`.

- A public link's line in the share dialog says "password", "ended" or "ends" and its day, and "1 use" or "{n} uses" in
  the page's language; they were English in Arabic and Hindi.
- "Modified in the last N days" on a list Drive has whole counts the workspace's days, as the search does: near
  midnight, someone in another time zone saw yesterday's files as today's.
- The button for administrators to "where editors are turned on" is gone: it led to a page that only says it is not
  available. The sentence beside it says where (the server's configuration, or Drive's browser editors in the Store).
- The page starts through the frontend's `mountApp`; the interface lint has no baseline file any more.

## 0.19.0

Needs the same platform as 0.18.0. No interface change. The package's SQL reads as its final schema: `drive_secret` and
`007_old_key.sql` are gone, and the editor lock's `holder` is made with its table in `002_office.sql` (no more
`003_editor_holder.sql`). No installation was ever made from them, so a database is made afresh.

**One way to sign and check grants and editor tokens.** Before the vault, one key per workspace signed both, unsealed in
`drive_secret`; 0.17.0 kept it to check what it had signed, moved into the vault as `old-signing-key` at the first check
or by upkeep (under its row's lock, taken without waiting and retried), for ten hours and a day. No such key ever signed
anything someone outside holds, so it goes with its table, its move, its expiry and its upkeep step. A grant
(`{expiry}.v{n}.{mac}`) and an editor token (`{user}.{expiry}[.r].v{n}.{mac}`) name the version of Drive's key that
signed them; one that names none is refused like any other malformed one.

Tests: the end-to-end suite refuses a token and a grant without their version, makes a new version of Drive's key (what
the version before signed still opens, what is signed after names version 2), and keeps the sandbox check (the live
workspace's token does not open the copy). The checks of the old key went with it.

## 0.18.0

Needs platform 0.3.9 (Ferrum `22d082f7` or later), which reads apps' operator settings. No database change, no interface
change.

**Drive's settings can live in the database.** Drive declares the six settings it reads (`operator_settings` in
`app.yaml`): `drive.office_url`, `drive.office_wopi_url`, `drive.office_ips`, `drive.editors_url`, `drive.max_file_mb`
(32 unless set) and `drive.max_zip_mb` (128 unless set). Each is kept in the server's settings table, set with `ferrum
task settings set`, a settings document or the Operations screen, and applies at once: Drive reads it at each use, so
every replica takes a change within seconds, without a restart. The variables that set them until now
(`FERRUM_OFFICE_URL`, `FERRUM_OFFICE_WOPI_URL`, `FERRUM_OFFICE_IPS`, `FERRUM_EDITORS_URL`, `FERRUM_DRIVE_MAX_FILE_MB`,
`FERRUM_DRIVE_MAX_ZIP_MB`) still work and win over the table through this release; the server adopts their values into
the table once. Nothing to do on upgrade.

## 0.17.0

Needs a platform with the vault (Ferrum `8e6b1f0` or later). A database change (`drive/007_old_key.sql`: the column
`drive_secret.retired_at`) is applied at startup; nothing existing moves. No interface change.

**Grants and editor tokens are signed with keys from the vault.** One key per workspace signed both, kept unsealed in
`drive_secret`: whoever could read the database, or a dump of it, could forge the grant that opens a password-protected
link and an editor token for any file and person. Each is now signed with a key derived from Drive's own key in the
vault for its purpose (`link-grants`, `wopi-tokens`), made when needed and kept nowhere. What is signed names the version
of Drive's key it came from (`v1`), so a new version of that key (`ferrum task vault_rotate level:owner … owner:drive`)
leaves what was signed before working until it expires.

**What was signed before keeps working.** A grant lives an hour, an editor token ten hours. The old key moves into the
vault, sealed, as Drive's secret `old-signing-key`, and checks what it signed until ten hours and a day after it stopped
signing (`drive_secret.retired_at`; the day covers replicas of the previous build still signing with it while an upgrade
rolls out, or after a rollback), and nothing after. It moves the first time something it signed is checked, or at
Drive's next upkeep, a minute after the first start at most: once, even with replicas starting together (its row is
locked without waiting; a replica that finds it locked waits without holding a connection). From then on this build
never reads `drive_secret`. The build before still does, so its rows stay until the release after this one deletes them.

**When the vault is closed** (an installation with nothing to open its root with): opening the online editor, every WOPI
call, unlocking a link with its password and opening a password-protected link are refused with "Drive cannot sign or
check links and editor sessions right now: its keys are unavailable". Nothing is signed another way. Links without a
password and everything else work as before.

**A sandbox** never takes the old key, and its own keys are not the live workspace's: neither a link's grant nor an editor
token of the live workspace opens the copy.

**A workspace moved to another installation**: the platform's move copies the workspace's tables, not its keys in the
vault, so grants and editor tokens made before the move do not work after it (people unlock the link or open the editor
again). The old key travels in `drive_secret`, keeps its moment, and moves into the new installation's vault.

**Settings.** `FERRUM_OFFICE_URL`, `FERRUM_OFFICE_WOPI_URL`, `FERRUM_OFFICE_IPS`, `FERRUM_EDITORS_URL`,
`FERRUM_DRIVE_MAX_FILE_MB` and `FERRUM_DRIVE_MAX_ZIP_MB` are read through the platform's settings: the environment wins as
before, and the settings table's value applies once the platform's registry no longer marks them as read by Drive from
the environment.

**For other apps' tests**: Drive takes its vault handle as it registers, so register it as the server does,
`hooks.app("drive", &[], ferrum_app_drive::register)`; called outside that, the kernel refuses to boot.

Tests: the end-to-end suite opens the vault as a server does and registers Drive as the server does. It checks a token
and a grant the previous build made with its key in `drive_secret` (eight checks at once move the key once), signs and
checks with that table out of reach (nothing new matches the old key), refuses the old key's tokens and grants past its
time, never moves the old key in a sandbox (its tokens and the live workspace's new ones are refused there), lets upkeep
move what is left, and refuses plainly on a replica whose vault is closed. Two of its assertions were behind the code
before this release and are brought up to it: the editor's Share button is hidden (0.16.0), and the platform's
exporter gives headings an id.

Not in this release: the rows of `drive_secret` (the release after this one); grants and editor tokens that survive a
move to another installation (the platform's move would have to carry the workspace's keys in the vault).

## 0.16.2

Built with the Ferrum-Frontend commit named in `ui/dist/.source`. Needs no newer platform than 0.16.1; the editor service is the one the platform ships (Collabora Online 26.04), no change to its configuration.

The online editor for spreadsheets, presentations and Word files now opens in Ferrum's theme. Until now it followed the browser's own colour scheme: a person using Ferrum dark on a browser set to light got a light editor inside a dark page (and the other way round). Drive now sends the editor's own setting for it, `ui_defaults=UITheme=dark|light`, which Collabora honours on the address it is opened with (it also keeps `ui_theme` for the dialogs the editor opens in frames). Collabora has no message to change the theme of an editor that is already open, so when Ferrum's theme changes with a file open Drive opens the session again in the new theme, as it did before. In dark, Collabora darkens the document canvas as well (its own default; View has the switch for a white page).

Seen on a running server: a spreadsheet and a presentation, Ferrum light on a browser set to dark and Ferrum dark on a browser set to light, before and after (the editor's `data-theme` and body colour read from its frame), and the editor reopening dark when Ferrum goes dark with the file open; the versions list of a file with eleven versions in both themes. The address was rewritten in the browser to what this build sends: the server on 5240 runs 0.16.1 until it is rebuilt. 135 interface tests and 35 Rust tests.

Not in this release: switching an open editor's theme without reopening it (Collabora 26.04 has no message for it); a white document canvas in dark; comment authors by display name (Drive holds none: they show as the address before the @); the bar's tray says "Stopped", not that the parts were discarded; closing the page does not cancel a large upload; desktop sync, WebDAV and offline use; search inside office and PDF files; thumbnails made by the server; transfer of ownership; downloading an office file as PDF.

## 0.16.1

Needs a platform at 5203c98 or later (comments in Word exports, the cancel route, the bar's upload tray). Built with the Ferrum-Frontend commit named in `ui/dist/.source`.

A Word export of a live document carries its comments: each thread with its author, its replies in order and whether it is resolved, anchored to the words it was made on. A comment whose words were since deleted keeps them as a quote, and the download says how many there were. Only a reader who may see comments gets them; a public link's export carries none and says nothing about them. HTML, PDF, Markdown and text exports, and a zip holding live documents, list comments among what they could not carry. An export of an older version carries no comments (their anchors belong to the text of its day).

Stop on a large upload removes what was sent, at once; stopping again does nothing. On a server without that route the parts are kept for a day as before and the panel says so.

Large uploads and new versions show in the bar's upload tray, with progress in bytes, the retry note, Stop and Retry. Drive's own panel appears only on a server whose bar cannot track them.

Seen on a running server: a document with a resolved thread, a reply and a comment on deleted text exported to Word and read in LibreOffice with notes in the margin; a public link's Word file with no comments part; a 60 MB upload and a version upload in the bar's tray through a stalled part, the tries spent, Retry and Stop (the server answers 404 for the upload afterwards). 135 interface tests and 35 Rust tests.

Not in this release: comment authors by display name (Drive holds none: they show as the address before the @); the bar's tray says "Stopped", not that the parts were discarded; closing the page does not cancel a large upload (its parts stay for a day and the tray says the upload stopped); desktop sync, WebDAV and offline use; search inside office and PDF files; thumbnails made by the server; transfer of ownership; downloading an office file as PDF.

## 0.16.0

Drive works the way people expect a drive to. Built with Ferrum-Frontend 99d45a0; needs a platform at 6f94c5a or later (the exporters) and, for office files, the online editor the platform now ships on by default.

**Previews in place.** Opening a file shows it inside Drive, with the arrow keys moving through the folder and Escape closing: pictures (fit, zoom, rotate), video and audio (ranged requests, so they seek), PDF drawn in the page with page numbers, zoom, selectable text and a search that marks the matched word, text, Markdown, CSV as a table, JSON and code. Office files open read-only in the online editor; without one, the page says what the administrator has to turn on, with Download. Pictures up to 1 MB show themselves in the grid.

**A preview can never change a file.** A preview's editor session gets a token that cannot write, whoever is looking: saves and locks are refused for it. "Edit online" starts a real session. The editor follows Ferrum's light or dark theme and language, relaunches when the theme changes, no longer shows a second Share button or user list, and when it does not answer the page says so ("The office editor is not answering. Your file is safe in Drive.") with Retry and Download, never an internal address.

**Versions.** Upload a new version of a file, name a version and keep it, restore or download any version. Drive says how many versions it keeps; a kept version is never pruned and does not count against the limit (at most 25 kept per file).

**Download and upload.** A folder or a selection downloads as one zip (names made safe, duplicates numbered, live documents as web pages, capped at 128 MB and 5,000 files). Files over the single-request limit upload in resumable parts; a connection that drops or stalls for 30 seconds retries with backoff from the last part the server has, going offline waits instead of using up tries, and an Uploads panel shows going, retrying and stopped with Retry. A name clash asks once: keep both, replace as a new version, or skip, for one or for all. The upload limit is said before the upload starts.

**Organising.** Move and copy with a folder picker or by dragging onto folders and breadcrumbs, rename inline (F2), star, Ctrl or ⌘ C, X, V and A, Space to preview; move, copy, trash and rename say what happened and offer Undo, and trash no longer asks first. Trash says when it is purged; Empty trash and Delete forever name and count what goes. Filters for type, owner, date and location combine with search, which says what it searches (names, and the contents of Ferrum documents). Recent shows 100 items.

**Live documents.** They export from Drive and from public links as Word, PDF, HTML, text and Markdown through the platform's exporters, which now keep the formatting; when a format could not carry something the download says so (`x-ferrum-not-carried`, and `not_carried` in `read_document`). A Word file offers "Open as a Ferrum document" when Docs is installed (Docs 0.8), last in Open with and never the default; the Word file is left as it is.

**The activity log** records a preview as a view, a download as a download, and grid thumbnails and the later parts of a ranged read as nothing.

The first page loads less: the entry script is 150.7 KB (it was 183.0), with menus, the preview, uploads and the selection bar loaded when needed. 128 interface tests and 33 Rust tests. axe finds no violation of Drive's own on the list, grid, previews, share dialog and versions in both themes. File sizes read correctly right to left. The new words are in Arabic and Hindi.

Not in this release: desktop sync, WebDAV and offline use; search inside office and PDF files; thumbnails made by the server (large pictures and PDFs show a type icon); transfer of ownership; downloading an office file as PDF; comments in a Word export; a resumable upload cannot be cancelled on the server (its parts expire after 24 hours) and does not appear in the bar's upload tray; the stall watchdog for single-request uploads lives in the bar and is being added there; the editor's own title bar still repeats the file name; resume after reloading the page and choosing the file again was not tried.

## 0.15.1

The interface follows the upgraded design system, rebuilt with Ferrum-Frontend 76c4fad. Text uses the kit's type roles (nothing under 12px) and controls its height tokens; loading shows skeletons shaped like what is coming; empty, no matches, denied, offline and failed are told apart; status colours come from stored state ids. The interface check now runs the UI lint against an empty baseline. A search or filter that hides every file offers to clear it; a refused folder is shown as refused, not as empty. A search result's snippet stays inside the name column, clamped to two lines. The share dialog fills the platform's frame instead of drawing a second one inside it.

## 0.15.0

Links that belong to the workspace (FEO-036). A public link names someone of the workspace who can manage what it shares to answer for it (`create_link` `answerable`, "Answered for by" in the share dialog), and then stays when its maker leaves; one its maker made alone still goes to their successor or stops. When someone leaves, every link it touches says whose leaving it went through and what became of it (Stayed, Passed On, Stopped or Kept), in the share dialog and in the Drive Public Links report, whose new Through Departures choice is the access review of a departure. A link they answered for passes to their successor, or stops when nobody takes over.

## 0.14.12

Rebuilt with Ferrum-Frontend 43d7779: the names of its models, fields and manifest in Arabic and Hindi (266 each in ui/src/locales/names, which the platform serves to every page of the workspace, so a record's labels, the launcher and the bar read in the person's language), and the sentences its pages still showed in English (split around a link or a figure, built in code from a template or word by word) whole and translated (430 words each in ui/src/locales). Translated by the model, to be reviewed by native speakers.

## 0.14.11

Rebuilt with Ferrum-Frontend 046a3a2: the sentences its pages built in code (counts, dates, what a toast or a screen reader says) go through t() too, as whole sentences where code chose a word, and carry built-in Arabic and Hindi (382 words each in ui/src/locales, translated by the model and to be reviewed by native speakers).

## 0.14.10

The assistant knows what its records mean in its pages (contributes.shell.assistant): their states, what counts and where figures come from, with questions it suggests asking there.

## 0.14.9

Rebuilt with Ferrum-Frontend 389b2af: its own words carry built-in Arabic and Hindi (323 words each, ui/src/locales, translated by the model and to be reviewed by native speakers), fetched for the page's language only. The labels it keeps in objects, its dialogs, its page titles and the words it keeps in variables go through t() as well, and the names and sizes it shows as they are keep their order right to left. Its pages are drawn once their words are in, and its entry carries only the parts of the kit it uses.

## 0.14.8

Rebuilt with Ferrum-Frontend 1f5981d: an action's link, code or token shown once is kept in a dialog to copy, and on a page that reads right to left, English left untranslated keeps its own order. Its own words go through the kit's t() (270 places), so a workspace's own words for its language reach them, and Admin, Interface words lists them under it (dist/words.json).

## 0.14.7

Rebuilt with Ferrum-Frontend 8a1c2e7: a workspace's own words for its interface (Admin, Interface words) reach its pages as they load; an attachment field that holds a picture shows it; and a value another record already has is said so, where the form said the record had been changed by someone else. Its own screens' margins, paddings, borders, alignment and insets go by the line's start and end, so they mirror right to left as the kit's do; what it places by coordinates (boards, timelines, charts, handles) stays as it was.

## 0.14.6

Rebuilt with Ferrum-Frontend 9d80f4f: right to left, its pages mirror as they read (icons that point along the line, margins and alignment by the line's start and end, arrow keys along it), and the records pages' words are in Arabic and Hindi.

## 0.14.5

Rebuilt with Ferrum-Frontend 204b713: a new record's box whose default is 1 shows ticked, as it is saved.

## 0.14.4

Rebuilt with Ferrum-Frontend 6cfda39: an action's dialog says every refusal, the errors on what the action made (another record's rows) among them, and an action with parameters and a confirmation asks once.

## 0.14.3

Rebuilt with Ferrum-Frontend b39fffb: its pages show times on a person's own clock when they chose one on their Account page, while today and due dates stay on the workspace's day.

## 0.14.2

A share's end dates are the workspace's days. Rebuilt with Ferrum-Frontend d350579, so its records' pages show times on the workspace's clock too, a draft numbered on submit is headed as a draft, and a record of an app that is not installed says so.

## 0.14.1

Rebuilt with Ferrum-Frontend 20d08e5: a record page reads an empty number or check as the server does, so an action whose condition needs one shows, and a workspace's settings open as their one record.

## 0.14.0

Uploads past the most a request carries (FERRUM_DRIVE_MAX_FILE_MB, 32 MB unless set) used to be left out. Now they go to the platform in parts that survive a dropped connection (Ferrum's uploads in parts, FERRUM-OPS-006), up to the platform's 2 GiB, and Drive adopts the stored file into the folder with `POST /adopt?folder&name&file&on_conflict`.
- Only the caller's own stored file is adopted, one that is not yet anyone's and not public, and only once.
- Its type comes from its name alone: common media, documents and archives, else bytes, because Drive does not read it whole.
- A live document is uploaded whole.
- Chosen again after a reload, the same file goes on from where its upload stood.
- The workspace's own limit on a file (`max_upload_mb`, up to 1024) now holds by itself. It is no longer capped by what one request carries, which `limits.request_bytes` now reports.
- Files up to the request limit still go through the shell, which carries on with them across pages. Built with Ferrum-Frontend 7cebd29.

## 0.13.0

Downloads stream: a file's content, or a version's, and a guest's download through a shared link, are sent by the server straight from storage, whatever their size, instead of being read whole into memory first (Ferrum's SiteResponse::file, FERRUM-OPS-006). A live document's current content is still made from the document itself.

## 0.12.3

Rebuilt with Ferrum-Frontend ae13c69: in a workflow state that names what may change, the other fields show read-only, and the fields the state needs show required.

## 0.12.2

Rebuilt with Ferrum-Frontend daeadda: after an action runs, a record page shows what the action said it did rather than only that it is done.

## 0.12.1

Rebuilt with Ferrum-Frontend 89b7cc7: a field's label names its control for assistive technology, and a record whose title is a link shows that record's title, not its id.

## 0.12.0

- A folder with more than 200 items shows all of them. The list loads a hundred at a time as you
  scroll, says how many there are ("Showing 300 of 1,340"), and has a Show more button for those who
  prefer to press. Search results, the trash, the Sheets, Slides and PDF pages and a folder opened
  from a public link page the same way.
- The share dialog sets a link up before it is made: who may do what with it, when it ends, a
  password (with one made for you to read out), a limit on uses, and a note the people who open it
  read. It shows the workspace's rules first ("Links in this workspace need a password and end within
  7 days"), asks for what they require and says so before a link is refused. It lists the links made,
  how they stand (working, ended, used up), their uses and when each was last opened. Sharing with
  someone outside the workspace says at once when the rules do not allow it.
- Who has access reads in groups: the owner, the team folder, people given the item, and, under the
  folder each comes down from, those who have it through a folder above. A person's role changes in
  place.
- Several items at once: choose them with the boxes (Shift for a stretch), then move, copy, share,
  download or trash them all. Items move by dragging them onto a folder in the list, the path above it
  or the places beside it (Ctrl or Option copies), and from a menu and a destination picker by
  keyboard or touch. A move shows at once and comes back with the server's reason if it is refused.
- Files and folders dropped on the page are uploaded, folders with the folders in them; Upload has
  Files and Folder. The page says what it will do while they are held over it, leaves out what Drive
  would refuse (too large, a folder it cannot make) and tells why.
- Team folders on screen: the places beside the list show each team folder with how full it is.
  Anyone who manages one sees its members, changes their roles, removes them and adds several people
  at once; Drive administrators make team folders and set how much space each may use. Everyone sees
  their own storage, amber near the limit.
- Sort and filter chips: sort by name, date, size or type, either way, and filter by type, when it
  changed and who owns it. They are kept in the address. Keys: j and k or the arrows move through the
  list, x chooses, m moves, c copies, h shares, s stars, F2 renames, Delete trashes (after asking), n
  makes a folder, u uploads, / searches and ? lists them.
- New documents, spreadsheets and presentations open in the editor the workspace has: a workspace with
  only browser editors no longer lands on "cannot be opened online".
- Files and folders are found in the bar's search (⌘K and Ctrl+K): `GET /api/app/drive/find`, Drive's
  provider for it, answers by name and, for live documents, by their words.
- Links carry a note (`note` on `create_link`, up to 280 characters), which `list_links` returns and
  the link's page shows. `list_links` also returns the workspace's link rules (`policy`); `usage`
  tells whether the person administers Drive and the largest upload and the days the trash keeps
  things.
- A live document downloads from its menu as a web page, not as its inner state. Colours in the
  interface come from the theme, so dark mode and high contrast follow; places that were left
  without a loading, empty or error message have them.
- Personal data: a person's request now reaches what Drive keeps of them. An erasure blanks their name on versions, shares, links, comments, activity and stars; files, folders and spaces they own are exported and kept until they are handed over.

## 0.11.1

- Saving templates takes turns within a workspace, so its limit of 200 holds even when two
  administrators save at the same moment.

## 0.11.0

- Templates for new documents, spreadsheets and presentations (Ferrum platform.md, Office): New
  offers "From a template…" beside the blank files, and Sheets and Slides offer their own. Drive
  comes with Word documents (Meeting notes, Project brief, Report, Letter), Excel workbooks (Budget,
  Expense report, Task tracker) and PowerPoint presentations (Project update, Team meeting), and a
  Drive administrator saves any Office file as one of the workspace's templates from its menu,
  where they can also delete them. A template keeps its own copy of the file.
- Actions for people and AI agents: `list_templates`, `create_from_template`, `save_as_template` and
  `delete_template`; `POST /new` takes a `template`. A new file's name keeps an extension it already
  has (`Plan.xlsx`, not `Plan.xlsx.xlsx`).

## 0.10.0

- Comments on a live document's text and in threads (Ferrum collaboration.md, C3): `add_comment`
  takes an `anchor` (Yjs relative positions) and a `quote` for documents edited live, and `reply_to`
  for a reply, whose thread's author is told. `resolve_comment` resolves or reopens a thread for anyone
  who may comment. `list_comments` returns all of it; the action declares its parameters for agents.
- The details panel shows threads: replies under their comment, the words a comment is on, and who
  resolved it.

## 0.9.0

- Images in documents edited live (Ferrum collaboration.md, C3): uploaded to the document
  (`POST /files/<document>/images`, Edit), shown to whoever may view it, kept and paid for by the
  document, copied with its copies and restored versions, and adopted by a document they are pasted
  into at its next save (when the editor saving it may view them). Deleting a document for good
  refunds its images; moving it moves their usage.
- Documents download as Word files (`format=docx`): headings, lists, checklists, tables with merged
  cells, links, images and suggestions as tracked changes. Pages and PDFs carry their images; public
  links' pages show them.

## 0.8.1

- The list is drawn with the suite's components: each item shows what it is (a folder, a document, a
  spreadsheet, a presentation, a PDF, an image, a video, a sound, an archive) in its kind's colour
  beside its name, and one menu per row holds opening, Open with, details, sharing, the star,
  renaming, downloading and the trash. Join stays on the row while others edit the file.
- Documents edited live show their names without `.fdoc`; renaming one keeps it a live document.
- The New menu and Upload have icons; the folder path shows under the title only inside a folder.
- The file picker (the `pick file` intent) shows each file's kind, and its list starts right under
  the search field.

## 0.8.0

- Drive's own interface (Ferrum docs/plan/apps-ui.md, U4a), out of the web app: `ui/`, at `/drive/`
  with Sheets, Slides and PDF (Drive's files of one kind, each with its New button) as launcher
  entries of their own, served by the platform under its bar and embedded in the crate (`UI`, from
  `ui/dist`). It heads the Workspace family (`ui.family`), whose navigation Docs draws too.
- Pages: the online editor at `/drive/edit/{file}`, browser editors at `/drive/edit/{file}/{editor}`,
  a viewer at `/drive/view/{file}` (images and documents in the page, PDFs in the browser's viewer),
  `/drive/item/{id}` for `/open/DriveFile/{id}` and `/open/DriveFolder/{id}`. Documents edited live
  open in Docs' editor (`/docs/d/{file}`), or in the viewer where Docs is not installed.
- For other apps: the intents `pick file` (`{files: [{id, name, size, url}]}`), `preview file` and
  `share file` (`{id}`), and the contextual side panel `details` (comments, versions, activity of
  `{file}`).
- Shared links' page is Drive's public page `/drive/s/{workspace}/{link}` (`shell.public`); guest
  invitations and new links name it. Links mailed before keep working (the web app sends
  `/app/s/…` there).
- Uploads go through the shell, which carries on with them in other pages; an upload sent with an
  `Idempotency-Key` is stored once, so one sent again after its page went away returns the file it
  made.
- Needs Ferrum platform 0.3.2.

## 0.7.1

- The online editor talks to the web app (Ferrum docs/plan/collaboration.md, C2). CheckFileInfo
  names the web app's origin (`PostMessageOrigin`, from `PUBLIC_URL`). It asks the editor to hand
  its Share button (Manage access only), version history and close button to the page, which opens
  Drive's own panels, and gives the person's email (`UserExtraInfo`). Collabora's page is opened
  with `closebutton=1` and `revisionhistory=1`, which show those two buttons.
- Presence marks someone editing a file a browser editor holds (`"editor": "browser"`), so the web
  app offers to join only people editing together.

## 0.7.0

- Documents for people and AI agents. `create_document` makes a live document from Markdown,
  `read_document` reads one (as its editors left it, or a version) as Markdown, text or HTML, and
  `append_to_document` adds Markdown at the end as a change everyone with it open sees at once.
- Search finds live documents by what they say, with a one-line `snippet`; their words are kept
  whenever a version is written or something is added (`005_documents.sql`), and upkeep keeps
  those of older documents. `live` keeps search, recent, starred and shared-with-me to them.
- Browser editors 0.1.1: the add-on accepts any Drive since 0.4 (0.1.0 asked for 0.4.x, so Drive
  could not be upgraded where it was installed). Upgrade Browser editors first, then Drive.

## 0.6.0

- Live documents (Ferrum docs/plan/collaboration.md, C3): `.fdoc` files everyone with access edits
  at once in the web app, over the platform's `/ws/docs/drive/{file}`. View and Comment read them,
  Edit and Manage change them. What their editors typed becomes a new version when they leave or
  every ten minutes. Uploads and check-out never replace one; restoring a version makes a copy.
  Copies, downloads and exports (HTML, PDF, text) take the live content, and guests on a link see
  it as a page. `POST /new?kind=fdoc` makes one.

## 0.5.0

- Guests (Ferrum docs/plan/collaboration.md, C5). Sharing with someone outside the workspace makes a Download link for them alone and mails it to them, under the workspace's rules for public links. Sharing with them again replaces it; deactivated colleagues are refused. Links carry the `email` they were sent to, and the report Drive Public Links shows it.
- `create_link` answers the address of the web app's page for the link (`page`), which people open, beside the API address (`url`).

## 0.4.1

- Working together (Ferrum docs/plan/collaboration.md, C1).
  * Comments can mention people (`mentions`, emails). Those who may see the file are told in the
    bell and by mail, and the file's owner hears of comments by others.
  * Open pages report who has a file open, viewing or editing (`POST presence/<file>`). Anyone who
    may see the file sees who did so in the last 90 seconds (`GET presence?files=`).
  * `request_access` asks an item's owner, or a team folder's managers, to share it. A request
    counts once a day, and the answer never says whether the item exists.

## 0.4.0

- Browser editors (Ferrum docs/plan/browser-editors.md). Drive offers the extension point
  `drive.editor`, and its add-on Browser editors (`drive-editors`, shipped with Drive) contributes
  GridCraft (xlsx, csv, tsv), WordCraft (docx, odt, rtf) and PdfCraft (pdf). They run in the
  browser from the operator's editor server (`FERRUM_EDITORS_URL`); each save is a new version,
  made with the person's rights.
- One editor lock per file, shared by browser and online editor sessions, now records who holds
  it. While a session holds a file, others open it read-only and are told who is editing.
- Uploads, restores and check-ins no longer overwrite a file that an editor session holds. They
  are refused until it closes; before, the next online save turned such a version into an old one.
- Saves can carry the version they were made from (`base`): a file that changed since it was
  opened is not overwritten.

## 0.3.0

- Large files. Uploads, new versions and the editor's saves take files up to the operator's
  `FERRUM_DRIVE_MAX_FILE_MB` (32 MB unless set, at most 1 GiB). The workspace's Largest Upload
  goes up to 1024 MB, and the operator's limit caps it. Drive's other routes accept at most 1 MB
  each. The server reads no request body past its route's limit (Ferrum 0.3 with per-route body
  reading).

## 0.2.1

- WOPI proof keys: when the editor server publishes a proof key, every WOPI call must carry a valid
  proof signature over its token, URL and time (current or previous key, at most 20 minutes old).
  Unsigned calls are refused. Checked against Collabora Online 26.04 with a mounted key.

## 0.2.0

- Online editing: an editor server the operator runs (Collabora Online, or ONLYOFFICE Docs in WOPI
  mode, set with `FERRUM_OFFICE_URL` and `FERRUM_OFFICE_WOPI_URL`) opens Drive files with the
  person's own rights and saves every change as a new version. `POST /editor/{file}` returns the
  editor page and a token bound to the workspace, the file, the person and ten hours. The WOPI
  endpoints (`/api/site/{tenant}/drive/wopi/files/{file}`) lock the file while it is open, accept
  saves only from the session holding the lock, and can be limited to the editor's addresses
  (`FERRUM_OFFICE_IPS`). `POST /new?kind=docx|xlsx|pptx|odt|ods|odp` makes a blank document for
  the editor to fill.

## 0.1.0

- First release. Drive gives every person a space and teams shared folders with members and quotas.
  Uploads are typed from their bytes and hashed, keep every version (restorable, with a workspace
  limit) and can be checked out. Items are shared with people or roles at View, Comment, Edit or
  Manage, inherited down folders, optionally until a date, and published as public links with
  expiry, passwords and download limits. Move, copy, trash, restore, delete for good and a trash
  purge job complete the file system; search, recent, starred, shared-with-me, comments, an
  activity log and storage reports sit on top. Folders and files are invisible to the generic API
  for everyone but Drive administrators: people use actions on their own Drive Space (also over
  MCP) and the Site endpoints, which check every item against Drive's sharing rules.
