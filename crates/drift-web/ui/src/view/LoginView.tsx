import { useEffect, useRef, useState } from "react";
import { loginMessage, signInMethods, oauthStartPath, type LoginResult, type OAuthProvider, type SignInMethods } from "../auth/api";
import { isWaiting, secondsLeft, startCountdown, type Countdown } from "../auth/countdown";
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
  const [methods, setMethods] = useState<SignInMethods | null>(null);
  const [discoveryError, setDiscoveryError] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [wait, setWait] = useState<Countdown | null>(null);
  const user = useRef<HTMLInputElement>(null);
  const pass = useRef<HTMLInputElement>(null);
  const waiting = wait !== null;
  const now = useNow(waiting, 250);
  const left = secondsLeft(wait, now);
  const blocked = busy || (waiting && isWaiting(wait, now));

  useEffect(() => {
    let current = true;
    setDiscoveryError(false);
    void signInMethods().then(result => {
      if (current) setMethods(result);
    }).catch(() => {
      if (current) setDiscoveryError(true);
    });
    return () => { current = false; };
  }, [attempt]);
  useEffect(() => {
    if (methods?.password && methods.oauth.length === 0) user.current?.focus();
  }, [methods]);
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
          if (blocked || !methods?.password) return;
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
          <span className="login-emoji" aria-hidden="true">≈</span>
          <div>
            <h1>{t.signInTitle}</h1>
            <p className="login-slogan">{t.appSlogan}</p>
          </div>
        </div>
        <p className="why">{reasonText(reason)}</p>
        {!methods && !discoveryError && <p className="login-discovery" role="status">Loading sign-in options…</p>}
        {discoveryError && <div className="login-error" role="alert">
          Could not load sign-in options. <button type="button" className="login-retry" onClick={() => setAttempt(a => a + 1)}>Try again</button>
        </div>}
        {methods && methods.oauth.length > 0 && <div className="oauth-options" aria-label="OAuth sign-in">
          {methods.oauth.map(provider => <a key={provider} className="oauth-button" data-provider={provider} href={oauthStartPath(provider)}>
            <ProviderMark provider={provider} />
            <span>Continue with {providerName(provider)}</span>
            <span className="oauth-arrow" aria-hidden="true">↗</span>
          </a>)}
        </div>}
        {methods?.password && methods.oauth.length > 0 && <div className="login-divider"><span>or use your local account</span></div>}
        {methods?.password && <>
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
        </>}
        {methods && !methods.password && methods.oauth.length === 0 && <p className="login-error" role="alert">No sign-in methods are configured. Contact the server operator.</p>}
        <footer className="login-links"><a href="/">← Back to drift</a><a href="/privacy">Privacy Policy</a></footer>
      </form>
    </main>
  );
}

function providerName(provider: OAuthProvider): string {
  switch (provider) {
    case "google": return "Google";
    case "github": return "GitHub";
    case "gitlab": return "GitLab";
  }
}

function ProviderMark({ provider }: { provider: OAuthProvider }) {
  if (provider === "google") return <svg aria-hidden="true" viewBox="0 0 48 48" width="20" height="20">
    <path fill="#4285F4" d="M43.6 24.5c0-1.4-.1-2.8-.4-4.1H24v7.8h11a9.4 9.4 0 0 1-4.1 6.2v5.2h6.7c3.9-3.6 6-8.8 6-15.1Z"/>
    <path fill="#34A853" d="M24 44c5.6 0 10.3-1.9 13.7-5.1l-6.7-5.2c-1.9 1.3-4.3 2.1-7 2.1-5.4 0-10-3.6-11.7-8.5H5.4v5.3A20 20 0 0 0 24 44Z"/>
    <path fill="#FBBC05" d="M12.3 27.3a12 12 0 0 1 0-6.6v-5.3H5.4a20 20 0 0 0 0 17.2l6.9-5.3Z"/>
    <path fill="#EA4335" d="M24 12.2c3 0 5.7 1 7.8 3.1l5.8-5.8A19.2 19.2 0 0 0 24 4 20 20 0 0 0 5.4 15.4l6.9 5.3A12.2 12.2 0 0 1 24 12.2Z"/>
  </svg>;
  if (provider === "github") return <svg aria-hidden="true" viewBox="0 0 24 24" width="20" height="20" fill="currentColor">
    <path d="M12 .75a11.25 11.25 0 0 0-3.56 21.92c.56.1.77-.24.77-.54v-2.1c-3.13.68-3.79-1.33-3.79-1.33-.51-1.3-1.25-1.64-1.25-1.64-1.02-.7.08-.69.08-.69 1.13.08 1.73 1.16 1.73 1.16 1.01 1.72 2.64 1.22 3.28.93.1-.73.39-1.22.71-1.5-2.5-.29-5.13-1.25-5.13-5.56 0-1.23.44-2.24 1.16-3.03-.12-.29-.5-1.43.11-2.98 0 0 .95-.3 3.1 1.16a10.8 10.8 0 0 1 5.65 0c2.15-1.46 3.1-1.16 3.1-1.16.61 1.55.23 2.69.11 2.98.72.79 1.16 1.8 1.16 3.03 0 4.32-2.63 5.27-5.14 5.55.4.35.76 1.03.76 2.08v3.1c0 .3.2.65.78.54A11.25 11.25 0 0 0 12 .75Z"/>
  </svg>;
  return <svg aria-hidden="true" viewBox="0 0 24 24" width="20" height="20">
    <path fill="#e24329" d="m12 22 4.4-13.5H7.6L12 22Z"/><path fill="#fc6d26" d="M12 22 2 8.5h5.6L12 22Zm0 0 10-13.5h-5.6L12 22Z"/><path fill="#fca326" d="M2 8.5.3 13.8a1.5 1.5 0 0 0 .5 1.7L12 22 2 8.5Zm20 0 1.7 5.3a1.5 1.5 0 0 1-.5 1.7L12 22 22 8.5Z"/><path fill="#e24329" d="M2 8.5 4.4 1.2a.5.5 0 0 1 1 0l2.2 7.3H2Zm20 0-2.4-7.3a.5.5 0 0 0-1 0l-2.2 7.3H22Z"/>
  </svg>;
}
