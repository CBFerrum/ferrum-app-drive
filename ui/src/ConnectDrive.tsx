// How to mount Drive as a drive on a computer: the WebDAV address and what to sign in with.

import { t as tr } from "@ferrum/client";
import { Button, Dialog } from "@ferrum/kit";

export function ConnectDriveDialog({ onClose }: { onClose: () => void }) {
  const address = `${window.location.origin}/api/dav/drive/`;
  return (
    <Dialog open title={tr("Connect a drive")} onClose={onClose} footer={<Button onClick={onClose}>{tr("Close")}</Button>}>
      <p>{tr("Open Drive in your files app, or sync it with a tool such as rclone, with this address:")}</p>
      <p>
        <code>{address}</code>
      </p>
      <p>
        {tr("Sign in with your email and an app password: make one under")} <a href="/settings/app-passwords">{tr("app passwords")}</a>.
      </p>
      <ul>
        <li>{tr("Windows: Map network drive (the address must start with https).")}</li>
        <li>{tr("macOS: Finder, Go, Connect to Server.")}</li>
        <li>{tr("Linux: your file manager's Connect to Server, or davfs2 or rclone.")}</li>
      </ul>
      <p>{tr("Folders you delete there go to Drive's trash.")}</p>
    </Dialog>
  );
}
