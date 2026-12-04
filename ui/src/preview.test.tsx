// The preview's answers for a file Drive cannot show as itself: never an empty tab.

import { renderToString } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { EVERY_MS, MOST_MS, waitForPreview } from "./previewPoll";
import { FileBody, HeldBack, heldBack } from "./Preview";
import { retention } from "./Versions";

const draw = (name: string, o: { online?: boolean; admin?: boolean } = {}) =>
  renderToString(<FileBody id="f1" item={{ name, file_type: null }} online={!!o.online} admin={!!o.admin} down={() => {}} />).replace(/<!-- -->/g, "");

describe("the preview of a file with no way to show it", () => {
  it("asks for the PDF of an office file with no editor, saying it is being prepared", () => {
    // S7-D6 (the final packet, Preview.tsx point 4): an office file with no editor first asks for the PDF Drive makes of it
    // ("Preparing a preview…"); only when none can be made does the page say what is missing (see the polling test below).
    expect(draw("Plan.docx")).toContain("Preparing a preview…");
    // With an online editor the file opens in its read-only view instead.
    expect(draw("Deck.pptx", { online: true })).not.toContain("needs an office editor");
  });
  it("says so for any other type, and offers the download", () => {
    const html = draw("bundle.zip");
    expect(html).toContain("No preview for this type");
    expect(html).toContain("Download");
  });
});

describe("what Drive says about old versions", () => {
  it("says how many are kept and what happens to the rest", () => {
    expect(retention(100, 12, false)).toContain("newest 100 versions");
    expect(retention(100, 12, false)).toContain("12 here");
    expect(retention(5, 5, false)).toContain("the oldest one is removed when the next is added");
    // A kept oldest version is not about to go.
    expect(retention(5, 5, true)).toContain("5 here");
    // An older server does not say how many: no number is claimed.
    expect(retention(undefined, 3, false)).not.toMatch(/\d/);
  });
});

describe("an office file's preview, made when first asked for", () => {
  it("an office file polls until its preview is made", async () => {
    vi.useFakeTimers();
    let at = 0;
    const answers = [
      { ok: false, status: 404, retry: true },
      { ok: false, status: 404, retry: true },
      { ok: true, status: 200, retry: false },
    ];
    const asked: number[] = [];
    const done = waitForPreview(async () => (asked.push(at), answers[asked.length - 1]), {
      sleep: (ms) => new Promise((r) => setTimeout(() => ((at += ms), r()), ms)),
      now: () => at,
    });
    await vi.advanceTimersByTimeAsync(EVERY_MS * 2);
    expect(await done).toBe("ready");
    expect(asked).toEqual([0, EVERY_MS, EVERY_MS * 2]);
    vi.useRealTimers();
  });
  it("gives up after two minutes, and when no preview can be made", async () => {
    let at = 0;
    const never = { ok: false, status: 404, retry: true };
    const end = await waitForPreview(async () => never, { sleep: async (ms) => void (at += ms), now: () => at });
    expect(end).toBe("none");
    expect(at).toBeGreaterThanOrEqual(MOST_MS);
    expect(await waitForPreview(async () => ({ ok: false, status: 404, retry: false }), { sleep: async () => {}, now: () => 0 })).toBe("none");
  });
  it("an infected file shows the banner and no download", () => {
    // The banner and the missing button are decided by the scanner's word in `item_info`: `scan === "infected"`
    // (the server refuses the bytes, preview, pictures and words to every reader: drive_it, block "infected").
    expect(heldBack({ scan: "infected" })).toBe(true);
    for (const scan of ["clean", "unscanned", null, undefined]) expect(heldBack({ scan })).toBe(false);
    expect(heldBack(undefined)).toBe(false);
    const banner = renderToString(<HeldBack />);
    expect(banner).toContain("Held back by the malware scanner");
    expect(banner).toContain("found to be harmful");
    expect(banner).not.toContain("Download");
    // A clean file's body is the file, not the banner.
    const html = renderToString(<FileBody id="f1" item={{ name: "a.png", file_type: "Image" }} online={false} admin={false} down={() => {}} />);
    expect(html).not.toContain("Held back by the malware scanner");
  });
});
