import { createContext, useContext, useEffect, useState } from "react";
import type { ReadFileResult } from "../acp/client";
import { svgDataUri } from "../diff/preview";
import type { ImageSource } from "../lib/markdown";
import { t } from "../strings";

/** Reads a file of the project that the message is about. Without one, pictures stay text. */
export const ReadFile = createContext<((path: string) => Promise<ReadFileResult>) | null>(null);

/** The address to show a file under. An SVG in an `img` runs nothing and loads nothing. */
export function fileAddress(file: ReadFileResult): string | null {
  if (file.truncated || !file.content) return null;
  if (file.mimeType === "image/svg+xml") return svgDataUri(file.content);
  return file.mimeType?.startsWith("image/") ? `data:${file.mimeType};base64,${file.content}` : null;
}

export function MessageImage({ alt, src }: { alt: string; src: ImageSource }) {
  const read = useContext(ReadFile);
  const path = "file" in src ? src.file : null;
  const [loaded, setLoaded] = useState<{ path: string; address: string | null } | null>(null);
  const settled = loaded !== null && loaded.path === path && loaded.address !== null;

  useEffect(() => {
    if (path === null || !read || settled) return;
    let alive = true;
    read(path)
      .then(fileAddress, () => null)
      .then((address) => { if (alive) setLoaded({ path, address }); });
    return () => { alive = false; };
  }, [path, read, settled]);

  const address = "data" in src ? src.data : settled ? loaded.address : null;
  if (address) return <img className="msg-image" src={address} alt={alt} title={alt || undefined} />;
  const what = [alt, path].filter(Boolean).join(" — ");
  return <span className="msg-image-missing">{loaded || !read ? t.imageNotShown(what) : t.imageLoading(what)}</span>;
}
