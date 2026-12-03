import { ApiError, t } from "@ferrum/client";
import type { StateKind } from "@ferrum/kit";
import { previewKind } from "./kinds";
// What Drive's screens know about files and folders: their shape as the server lists them, what a
// name says about them, the person's level on them, and which editor opens a file. Pure, so it is
// tested without a browser.

export interface Item {
  id: string;
  kind: "file" | "folder";
  name: string;
  parent?: string | null;
  owner?: string | null;
  size: number | null;
  modified_at: string;
  modified_by: string | null;
  permission: string;
  /** A file's current version number. */
  version?: number | null;
  locked_by: string | null;
  starred?: boolean;
  trashed?: boolean;
  /** Document, Spreadsheet, Presentation, PDF, Image, Video, Audio, Archive, Text or Other. */
  file_type?: string | null;
  /** The top folder of the team folder the item is in; none in a personal space. */
  team?: string | null;
  is_team?: boolean;
  /** Found by a search: where it is, and for a document found by its words, where in it. */
  path?: string | null;
  snippet?: string;
  /** Shared with me: who shared it, and until when. */
  shared_by?: string | null;
  share_expires_at?: string | null;
  /** In the trash: when it went there. */
  trashed_at?: string | null;
  /** A thumbnail of the current version has been made by the server (`/files/{id}/thumbnail`). */
  thumbnail?: boolean;
  /** The item is the viewer's own: they may give it away. */
  owned?: boolean;
}

/** What the share dialog needs to know of an item. */
export type Shareable = Pick<Item, "id" | "name" | "kind">;

/** One item in full (`item_info`): where it is, its versions and comments. */
/** What a legal hold or a retention policy says of an item (`item_info`.custody). */
export interface Custody {
  held: boolean;
  held_inside?: boolean;
  kept_until?: string | null;
  kept_by?: string | null;
}

/** Whether a file's words are searchable (`item_info`.text_state): its text or text-recognition result's state. */
export interface TextState {
  kind: "text" | "ocr";
  state: "done" | "queued" | "running" | "failed" | "skipped" | null;
  note?: string | null;
}

export interface ItemInfo extends Item {
  custody?: Custody;
  /** The malware scanner's word on the current version. */
  scan?: "clean" | "unscanned" | "infected" | null;
  text_state?: TextState;
  parent: string | null;
  version?: number | null;
  created_at?: string;
  breadcrumbs?: Crumb[];
}

export interface Crumb {
  id: string;
  name: string;
}

export interface Listing {
  folder: Item;
  breadcrumbs: Crumb[];
  items: Item[];
  total: number;
  folders: number;
  files: number;
  limit: number;
  offset: number;
}

/** Where a file's bytes are (add `?inline=1` to show it in place, `?version=` for an older one). */
export const thumbnailUrl = (id: string, version?: number | null) => `/api/app/drive/files/${encodeURIComponent(id)}/thumbnail${version ? `?v=${version}` : ""}`;
/** Only an owner gives an item away, and never one in a team folder (it belongs to the team). */
export const canTransfer = (it: Pick<Item, "owned" | "team">) => !!it.owned && !it.team;
/** A picture the person may edit has a focal point to set. */
export const canSetFocal = (it: Pick<Item, "kind" | "name" | "file_type" | "permission">) => it.kind === "file" && previewKind(it.name, it.file_type) === "image" && allows(it.permission, "Edit");
export const previewUrl = (id: string, version?: number | null) => `/api/app/drive/files/${encodeURIComponent(id)}/preview${version ? `?v=${version}` : ""}`;
export const contentUrl = (id: string) => `/api/app/drive/files/${encodeURIComponent(id)}/content`;

/** Documents edited live (`.fdoc`): Docs' editor opens them. */
export const isLiveDoc = (name: string) => /\.fdoc$/i.test(name);

/** A name as people see it: a live document's without its `.fdoc`. */
export const shownName = (name: string) => (isLiveDoc(name) ? name.slice(0, -5) : name);

export const extension = (name: string) => (name.includes(".") ? name.slice(name.lastIndexOf(".") + 1).toLowerCase() : "");

/** What a person may do with an item, weakest first (the roles' `permission`). */
const LEVELS = ["View", "Comment", "Edit", "Manage"];
export const allows = (permission: string, needed: string) => LEVELS.indexOf(permission) >= LEVELS.indexOf(needed);

/** A size as people read it ("11 KB"), as one run of left-to-right text: in a right-to-left page a number and
 *  its unit would otherwise swap places ("KB 11"). Every size in Drive is made here. */
export function sizeLabel(bytes: number | null): string {
  if (bytes === null) return "";
  const text = plainSize(bytes);
  const rtl = typeof document !== "undefined" && (document.documentElement.dir === "rtl" || document.dir === "rtl");
  return rtl ? `\u2066${text}\u2069` : text;
}

function plainSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let n = bytes / 1024;
  let i = 0;
  while (n >= 1024 && i < units.length - 1) {
    n /= 1024;
    i++;
  }
  return `${n < 10 ? n.toFixed(1) : Math.round(n)} ${units[i]}`;
}

/** What a glyph shows: a folder, or the kind of file its name says. */
export type Look = "folder" | "text" | "sheet" | "slides" | "pdf" | "image" | "video" | "audio" | "archive" | "code" | "file";

const LOOKS: [RegExp, Look][] = [
  [/\.(fdoc|docx?|odt|rtf|txt|md)$/i, "text"],
  [/\.(xlsx?|ods|csv|tsv)$/i, "sheet"],
  [/\.(pptx?|odp)$/i, "slides"],
  [/\.pdf$/i, "pdf"],
  [/\.(png|jpe?g|gif|webp|svg|avif|heic|bmp|tiff?)$/i, "image"],
  [/\.(mp4|mov|webm|mkv|avi)$/i, "video"],
  [/\.(mp3|wav|ogg|m4a|flac|aac)$/i, "audio"],
  [/\.(zip|tar|gz|tgz|7z|rar|bz2|xz)$/i, "archive"],
  [/\.(json|jsonl|geojson|m?[jt]sx?|cjs|py|rb|go|rs|java|kt|c|h|cc|cpp|hpp|cs|php|sh|bash|zsh|sql|css|scss|less|html?|xml|ya?ml|toml|ini|conf|env|lua|swift|r|pl|vue|svelte|diff|patch|gradle|tf|proto)$/i, "code"],
];

export const lookOf = (kind: "file" | "folder", name: string): Look => (kind === "folder" ? "folder" : (LOOKS.find(([re]) => re.test(name))?.[1] ?? "file"));

/** Files the editor server opens (it says which in its discovery; these are the common ones). */
const OFFICE = /\.(docx?|xlsx?|pptx?|od[tsp]|rtf|csv)$/i;
export const editable = (name: string) => OFFICE.test(name);

/** Files Drive shows in its own viewer (`/drive/view/{file}`). */
export const viewable = (name: string) => /\.(pdf|png|jpe?g|gif|webp|svg|avif|fdoc)$/i.test(name);

/** A browser editor an add-on contributes to `drive.editor`. */
export interface BrowserEditor {
  id: string;
  title: string;
  kind: "browser";
  program: string;
  types: string[];
  max_mb?: number;
  app: string;
  version: string;
}

export interface EditorChoice {
  key: string;
  label: string;
  to: string;
  /** Another app's page (Docs' editor): a page load, not a move inside Drive. */
  external?: boolean;
  /** Why it cannot open this file. */
  unavailable?: string;
}

/** The offer to open a Word file as a new live Ferrum document (Docs' page makes it, beside the original). */
export const TO_DOC = "to-ferrum-doc";

/** Editors several people use at once on one file (browser editors are one person's at a time). */
export const shared = (key: string) => key === "online" || key === "live";

/** The editor "Open" uses: the first that can take the file. On narrow screens browser editors,
 *  made for a mouse and keyboard, are offered under "Open with" only. */
export function defaultEditor(choices: EditorChoice[], narrow: boolean): EditorChoice | undefined {
  // Making a Ferrum document of a Word file is an offer, never what "Open" does.
  return choices.find((c) => !c.unavailable && c.key !== TO_DOC && (c.key === "online" || c.key === "live" || c.key === "view" || !narrow));
}

/** The editors that open a file, the default first: Docs' editor for live documents, the online
 *  editor for office files, then the browser editors for its type; else Drive's viewer. */
export function editorsFor(
  file: { id: string; name: string; size: number | null },
  e: { online: boolean; browser: BrowserEditor[]; docs?: boolean },
): EditorChoice[] {
  const id = encodeURIComponent(file.id);
  const view: EditorChoice = { key: "view", label: t("Viewer"), to: `/drive/view/${id}` };
  if (isLiveDoc(file.name)) return e.docs === false ? [view] : [{ key: "live", label: t("Document editor"), to: `/docs/d/${id}`, external: true }, view];
  const out: EditorChoice[] = [];
  if (e.online && editable(file.name)) out.push({ key: "online", label: t("Online editor"), to: `/drive/edit/${id}` });
  const ext = extension(file.name);
  for (const b of e.browser.filter((b) => b.types.includes(ext))) {
    const tooLarge = b.max_mb && (file.size ?? 0) > b.max_mb * 1024 * 1024;
    out.push({ key: b.id, label: b.title, to: `/drive/edit/${id}/${encodeURIComponent(b.id)}`, unavailable: tooLarge ? t("larger than {max_mb} MB", { max_mb: String(b.max_mb) }) : undefined });
  }
  if (viewable(file.name)) out.push(view);
  // A Word file can also become a live Ferrum document beside it, when Docs is there: after the editors, never the default.
  if (e.docs && /\.docx$/i.test(file.name)) out.push({ key: TO_DOC, label: t("Open as a Ferrum document"), to: `/docs/open/${id}`, external: true });
  return out.sort((a, b) => Number(!!a.unavailable) - Number(!!b.unavailable));
}

/** Which state a failed request is: refused (403), unreachable (no answer, 502-504), or broken. */
export function problemKind(e: unknown): StateKind {
  const status = e instanceof ApiError ? e.status : -1;
  return status === 403 ? "denied" : status === 0 || (status >= 502 && status <= 504) ? "offline" : "failed";
}
