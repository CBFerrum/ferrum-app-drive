// Gives an item to someone else (`transfer_ownership`): it becomes theirs and counts in their storage; the person giving it
// keeps the access they choose.

import { useId, useState } from "react";
import { errorMessage, t as tr } from "@ferrum/client";
import { Button, Dialog, Field, toast } from "@ferrum/kit";
import type { Shareable } from "./files";

const KEEP = ["Edit", "Comment", "View", "None"] as const;
const keepLabel = (k: (typeof KEEP)[number]) => (k === "Edit" ? tr("Can edit") : k === "Comment" ? tr("Can comment") : k === "View" ? tr("Can view") : tr("No access"));

export function TransferDialog({ item, give, onClose }: { item: Shareable; give: (to: string, keep: string) => Promise<unknown>; onClose: () => void }) {
  const ids = useId();
  const [to, setTo] = useState("");
  const [keep, setKeep] = useState<(typeof KEEP)[number]>("Edit");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const submit = async () => {
    setBusy(true);
    setError(null);
    try {
      await give(to.trim(), keep);
      toast(tr("{name} now belongs to {to}", { name: item.name, to: to.trim() }), "success");
      onClose();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      title={tr("Transfer ownership of {name}", { name: item.name })}
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>{tr("Cancel")}</Button>
          <Button variant="primary" loading={busy} disabled={!to.trim()} onClick={() => void submit()}>
            {tr("Transfer")}
          </Button>
        </>
      }
    >
      <form onSubmit={(e) => { e.preventDefault(); void submit(); }}>
        <p>{tr("It and everything in it will be theirs, and count in their storage.")}</p>
        <Field label={tr("Give it to (email)")} htmlFor={`${ids}-to`}>
          <input id={`${ids}-to`} className="input" type="email" value={to} onChange={(e) => setTo(e.target.value)} autoFocus />
        </Field>
        <Field label={tr("You keep")} htmlFor={`${ids}-keep`}>
          <select id={`${ids}-keep`} className="input" value={keep} onChange={(e) => setKeep(e.target.value as (typeof KEEP)[number])}>
            {KEEP.map((k) => (
              <option key={k} value={k}>
                {keepLabel(k)}
              </option>
            ))}
          </select>
        </Field>
        {error && <p role="alert" className="field-error">{error}</p>}
      </form>
    </Dialog>
  );
}
