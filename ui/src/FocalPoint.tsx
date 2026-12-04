// Sets where a picture's covers are centred (`set_focal_point`): a click on the picture, or the arrow keys (1% a press),
// Enter saves, Clear removes it. The picture is the server's preview of it.

import { type KeyboardEvent, type MouseEvent, useRef, useState } from "react";
import { api, errorMessage, t as tr } from "@ferrum/client";
import { Button, Dialog, StatePanel, toast } from "@ferrum/kit";
import { Skeleton } from "@ferrum/kit/primitives";
import { type Item, previewUrl } from "./files";

export interface Point {
  x: number;
  y: number;
}

const clamp = (n: number) => Math.min(1, Math.max(0, n));

/** The point after an arrow key (1% a press), or the same point for any other key. */
export function moved(p: Point, key: string): Point {
  const step = 0.01;
  const by: Record<string, [number, number]> = { ArrowLeft: [-step, 0], ArrowRight: [step, 0], ArrowUp: [0, -step], ArrowDown: [0, step] };
  const [dx, dy] = by[key] ?? [0, 0];
  return { x: clamp(Math.round((p.x + dx) * 100) / 100), y: clamp(Math.round((p.y + dy) * 100) / 100) };
}

export function FocalPointDialog({ item, space, onClose }: { item: Item & { focal_x?: number | null; focal_y?: number | null }; space: string; onClose: () => void }) {
  const box = useRef<HTMLDivElement>(null);
  const [point, setPoint] = useState<Point>({ x: item.focal_x ?? 0.5, y: item.focal_y ?? 0.5 });
  const [loaded, setLoaded] = useState(false);
  const [broken, setBroken] = useState(false);
  const [busy, setBusy] = useState(false);
  const [refused, setRefused] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const save = async (clear = false) => {
    setBusy(true);
    setRefused(null);
    try {
      await api.post(`/api/v1/DriveSpace/${space}/actions/set_focal_point`, clear ? { file: item.id } : { file: item.id, x: point.x, y: point.y });
      toast(clear ? tr("Focal point cleared") : tr("Focal point saved"), "success");
      onClose();
    } catch (e) {
      setRefused(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  const click = (e: MouseEvent) => {
    const r = box.current?.getBoundingClientRect();
    if (r && r.width > 0 && r.height > 0) setPoint({ x: clamp((e.clientX - r.left) / r.width), y: clamp((e.clientY - r.top) / r.height) });
  };
  const key = (e: KeyboardEvent) => {
    if (e.key === "Enter") {
      e.preventDefault();
      void save();
    } else if (e.key.startsWith("Arrow")) {
      e.preventDefault();
      setPoint((p) => moved(p, e.key));
    }
  };
  return (
    <Dialog
      open
      title={tr("Focal point of {name}", { name: item.name })}
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>{tr("Cancel")}</Button>
          <Button onClick={() => void save(true)} disabled={busy}>
            {tr("Clear")}
          </Button>
          <Button variant="primary" loading={busy} onClick={() => void save()}>
            {tr("Save")}
          </Button>
        </>
      }
    >
      <p className="faint">{tr("Click the part of the picture that matters most. Arrow keys move the point by one percent; Enter saves.")}</p>
      {broken ? (
        <StatePanel kind="failed" title={tr("This picture cannot be shown")} onRetry={() => (setBroken(false), setLoaded(false), setAttempt(attempt + 1))} />
      ) : (
        <div ref={box} className="drive-focal" role="application" tabIndex={0} aria-label={tr("Focal point: {x}% across, {y}% down", { x: Math.round(point.x * 100), y: Math.round(point.y * 100) })} onClick={click} onKeyDown={key}>
          {!loaded && <Skeleton className="h-48 w-full motion-reduce:animate-none" />}
          <img key={attempt} src={previewUrl(item.id)} alt="" draggable={false} onLoad={() => setLoaded(true)} onError={() => setBroken(true)} hidden={!loaded} />
          {loaded && <span className="drive-focal-mark" aria-hidden style={{ left: `${point.x * 100}%`, top: `${point.y * 100}%` }} />}
        </div>
      )}
      {refused && (
        <p role="alert" className="field-error">
          {refused}
        </p>
      )}
    </Dialog>
  );
}
