import { createRoot } from "react-dom/client";
import { t } from "./strings";

const root = document.getElementById("root");
if (!root) throw new Error("missing #root");
createRoot(root).render(
  <main className="shell">
    <h1>{t.placeholder}</h1>
  </main>,
);
