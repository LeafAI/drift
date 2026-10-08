import { useMemo } from "react";
import type { Controller } from "../store/controller";
import { t } from "../strings";
import { formatTokens } from "./format";
import { useStore } from "./hooks";
import { Chat } from "./Chat";
import { Composer } from "./Composer";
import { Sidebar } from "./Sidebar";

function Banner({ controller }: { controller: Controller }) {
  const { status } = useStore(controller.store);
  switch (status.kind) {
    case "connected":
      return null;
    case "connecting":
      return <div className="banner">{t.connecting}</div>;
    case "reconnecting":
      return <div className="banner warn">{t.reconnecting(status.attempt)} <button type="button" onClick={() => controller.retryNow()}>{t.retryNow}</button></div>;
    case "unauthorized":
      return <div className="banner error">{t.unauthorized} <button type="button" onClick={() => controller.retryNow()}>{t.retryNow}</button></div>;
    case "session_ended":
      return <div className="banner error">{t.sessionEnded} <button type="button" onClick={() => controller.retryNow()}>{t.retryNow}</button></div>;
    case "failed":
      return <div className="banner error">{status.message}</div>;
  }
}

export function App({ controller }: { controller: Controller }) {
  const { app, status, error } = useStore(controller.store);
  const session = app.activeId ? app.open[app.activeId] : undefined;
  const connected = status.kind === "connected";
  const commands = useMemo(() => session?.commands ?? [], [session?.commands]);

  return (
    <div className="app">
      <Sidebar
        sessions={app.sessions}
        activeId={app.activeId}
        onSelect={(id) => controller.select(id)}
        onNew={() => void controller.newSession()}
        onDelete={(id) => void controller.remove(id)}
      />
      <main className="main">
        <Banner controller={controller} />
        {error && <div className="banner error" role="alert">{error}</div>}
        {!session && <div className="hint center">{t.selectOrCreate}</div>}
        {session && (
          <>
            <header className="top">
              <h1>{session.title}</h1>
              {session.modes && (
                <label className="mode">
                  <span>{t.mode}</span>
                  <select
                    value={session.modes.current}
                    onChange={(e) => void controller.setMode(session.id, e.target.value)}
                    disabled={!connected}
                  >
                    {session.modes.available.map((m) => <option key={m.id} value={m.id} title={m.description}>{m.name}</option>)}
                  </select>
                </label>
              )}
              {session.usage && session.usage.size > 0 && (
                <span className="usage">{formatTokens(session.usage.used)} / {formatTokens(session.usage.size)} {t.tokens}</span>
              )}
            </header>
            <Chat session={session} />
            <Composer
              busy={session.busy}
              disabled={!connected || session.replaying}
              commands={commands}
              onSend={(text) => void controller.send(session.id, text)}
              onStop={() => controller.stop(session.id)}
            />
          </>
        )}
      </main>
    </div>
  );
}
