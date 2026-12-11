import { useEffect, useRef, useState } from "react";
import { loginMessage, type LoginResult } from "../auth/api";
import { isWaiting, secondsLeft, startCountdown, type Countdown } from "../auth/countdown";
import iconUrl from "../icon.svg";
import type { LoginReason } from "../store/controller";
import { t } from "../strings";
import { useNow } from "./hooks";

interface Props {
  reason: LoginReason;
  onSubmit(username: string, password: string): Promise<LoginResult>;
}

function reasonText(reason: LoginReason): string {
  switch (reason) {
    case "session_ended":
      return t.reasonSessionEnded;
    case "signed_out":
      return t.reasonSignedOut;
    case "refused":
      return t.reasonRefused;
  }
}

/**
 * The sign-in form.
 *
 * Plain form semantics on purpose: real `<input type="password">` with proper
 * `autocomplete` values and a submit button, so a password manager fills it and
 * Enter submits without any custom key handling. The password lives only in the
 * uncontrolled input and in the one call that sends it; it is never put in
 * React state, a ref that outlives the submit, a log, or the URL.
 */
export function LoginView({ reason, onSubmit }: Props) {
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [wait, setWait] = useState<Countdown | null>(null);
  const user = useRef<HTMLInputElement>(null);
  const pass = useRef<HTMLInputElement>(null);
  const waiting = wait !== null;
  const now = useNow(waiting, 250);
  const left = secondsLeft(wait, now);
  const blocked = busy || (waiting && isWaiting(wait, now));

  useEffect(() => user.current?.focus(), []);
  // Once the wait is over, drop it so the button comes back (and the message stops counting).
  useEffect(() => {
    if (wait && !isWaiting(wait, now)) {
      setWait(null);
      setError("");
    }
  }, [wait, now]);

  return (
    <main className="login">
      <form
        className="login-card"
        method="post"
        onSubmit={(e) => {
          // Never let the browser perform a real form submission: that would put the
          // credentials in a navigation instead of the request this page controls.
          e.preventDefault();
          if (blocked) return;
          const username = user.current?.value.trim() ?? "";
          const password = pass.current?.value ?? "";
          setBusy(true);
          setError("");
          void onSubmit(username, password)
            .then((result) => {
              if (result.kind === "ok") return;
              if (result.kind === "throttled") {
                setError(t.tooManyAttempts);
                setWait(startCountdown(Date.now(), result.retryAfterSeconds));
              } else {
                setError(loginMessage(result));
              }
              // A rejected password is cleared so it is not left sitting in the page.
              if (pass.current) pass.current.value = "";
              pass.current?.focus();
            })
            .finally(() => setBusy(false));
        }}
      >
        <div className="login-brand">
          <img src={iconUrl} alt="" width={28} height={28} />
          <div>
            <h1>{t.signInTitle}</h1>
            <p className="login-slogan">{t.appSlogan}</p>
          </div>
        </div>
        <p className="why">{reasonText(reason)}</p>
        <label>
          <span>{t.username}</span>
          <input ref={user} name="username" type="text" autoComplete="username" autoCapitalize="none" spellCheck={false} required />
        </label>
        <label>
          <span>{t.password}</span>
          <input ref={pass} name="password" type="password" autoComplete="current-password" required />
        </label>
        {error && <div className="login-error" role="alert">{waiting ? `${error} ${t.tryAgainIn(left)}` : error}</div>}
        <button type="submit" className="send" disabled={blocked}>{busy ? t.signingIn : t.signIn}</button>
      </form>
    </main>
  );
}
