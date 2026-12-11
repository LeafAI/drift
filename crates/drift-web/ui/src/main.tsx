import { createRoot } from "react-dom/client";
import { openBrowserSocket } from "./acp/socket";
import { tokenFromHash, withoutToken } from "./lib/connection-url";
import { initTheme } from "./lib/theme";
import { browserAuthApi } from "./auth/api";
import { Controller } from "./store/controller";
import { App } from "./view/App";

const root = document.getElementById("root");
if (!root) throw new Error("missing #root");

// A token typed after `#` never leaves the browser. Take it, keep it in memory,
// and take it out of the address bar and this history entry so it cannot be
// copied, bookmarked or read back by anything else on the page.
const token = tokenFromHash(location.hash);
if (token) history.replaceState(null, "", `${location.pathname}${location.search}${withoutToken(location.hash)}`);

const controller = new Controller({
  location: { protocol: location.protocol, host: location.host, hash: "" },
  token,
  openSocket: openBrowserSocket,
  auth: browserAuthApi(),
  // Empty: the server resolves it to its own working directory, which is the
  // project a session on this server belongs to. A browser has no cwd of its own.
  cwd: "",
});
initTheme();
controller.start();
createRoot(root).render(<App controller={controller} />);
