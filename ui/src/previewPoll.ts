// Asking again for a preview that is being made: every 3 seconds, for at most 2 minutes. Pure (the clock and the waiting are
// given), so it is tested without a browser or a timer.

export interface Answer {
  ok: boolean;
  status: number;
  /** The server said to ask again (`retry-after`). */
  retry: boolean;
}

export const EVERY_MS = 3000;
export const MOST_MS = 120_000;

/** "ready" when the preview is there; "none" when it cannot be made, or the time is up, or `stopped()` says the page moved on. */
export async function waitForPreview(
  ask: () => Promise<Answer>,
  o: { sleep: (ms: number) => Promise<void>; now: () => number; stopped?: () => boolean },
): Promise<"ready" | "none"> {
  const started = o.now();
  for (;;) {
    let answer: Answer;
    try {
      answer = await ask();
    } catch {
      return "none";
    }
    if (o.stopped?.()) return "none";
    if (answer.ok) return "ready";
    if (!(answer.status === 404 && answer.retry) || o.now() - started >= MOST_MS) return "none";
    await o.sleep(EVERY_MS);
  }
}
