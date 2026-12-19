import { createContext, useContext, useId, useLayoutEffect, useRef, useState,
  type ComponentProps, type ReactNode } from "react";
import { createPortal } from "react-dom";

type ButtonProps = ComponentProps<"button"> & {
  variant?: "primary" | "secondary" | "soft-action";
  compact?: boolean;
  busy?: boolean;
  danger?: boolean;
};

export function Button({ variant = "secondary", compact, busy, danger, disabled,
  className = "", ...props }: ButtonProps) {
  return <button type="button" {...props} disabled={busy || disabled} aria-busy={busy}
    className={["workspace-" + variant, compact && "ws-compact", danger && "danger",
      className].filter(Boolean).join(" ")} />;
}

export function IconButton({ label, className = "", ...props }: ButtonProps & { label: string }) {
  return <Button {...props} className={"ws-icon " + className} aria-label={label} title={label} />;
}

// Keep the action's state and callbacks in its panel, with a single header target.
const HeaderTarget = createContext<HTMLDivElement | null>(null);
export function WorkspaceShell({ title, action, children }: {
  title: string; action?: ReactNode; children: ReactNode;
}) {
  const [target, setTarget] = useState<HTMLDivElement | null>(null);
  return <>
    <header className="workspace-page-heading">
      <div><span className="workspace-overline">DRIFT WORKSPACE</span><h1>{title}</h1></div>
      <div className="ws-header-actions" ref={setTarget}>{action}</div>
    </header>
    <HeaderTarget.Provider value={target}>{children}</HeaderTarget.Provider>
  </>;
}

export function PageAction({ preview, children, ...props }: ButtonProps & { preview?: boolean }) {
  const target = useContext(HeaderTarget);
  const button = <Button variant="primary" {...props}>{children}
    {preview && <span className="ws-preview">Preview</span>}
  </Button>;
  return target ? createPortal(button, target) : button;
}

export function Toolbar({ children }: { children: ReactNode }) {
  return <div className="workspace-toolbar">{children}</div>;
}

export function Segments({ label, children }: { label: string; children: ReactNode }) {
  return <div className="workspace-segments" role="group" aria-label={label}>{children}</div>;
}

export function Field({ label, ...props }: ComponentProps<"input"> & { name: string; label: string }) {
  return <input aria-label={label} {...props} />;
}

export function Select({ label, ...props }: ComponentProps<"select"> & { name: string; label: string }) {
  return <select aria-label={label} {...props} />;
}

export function Section({ title, note, children }: { title: string; note?: string; children: ReactNode }) {
  return <section className="workspace-card">
    <header><h2>{title}</h2>{note && <span>{note}</span>}</header>
    <div className="workspace-card-body">{children}</div>
  </section>;
}

export function Notice({ children }: { children: ReactNode }) {
  return <p className="workspace-warning" role="status">{children}</p>;
}

export function EmptyState({ children }: { children: ReactNode }) {
  return <p className="workspace-empty" role="status">{children}</p>;
}

type DialogProps = { onDismiss(): void; children: ReactNode; busy?: boolean; className?: string }
  & ({ label: string; labelledBy?: never } | { label?: never; labelledBy: string });

export function WorkspaceDialog({ label, labelledBy, onDismiss, children, busy, className = "" }: DialogProps) {
  const ref = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const dialog = ref.current!;
    const trigger = document.activeElement;
    dialog.showModal();
    dialog.querySelector<HTMLElement>("[data-initial-focus]")?.focus();
    return () => {
      dialog.close();
      if (trigger instanceof HTMLElement && trigger.isConnected) trigger.focus();
    };
  }, []);
  return <dialog ref={ref} className={"ws-dialog dialog " + className} aria-label={label}
    aria-labelledby={labelledBy} aria-modal="true"
    onClick={event => {
      if (busy || event.target !== event.currentTarget) return;
      const rect = event.currentTarget.getBoundingClientRect();
      if (event.clientX < rect.left || event.clientX > rect.right ||
          event.clientY < rect.top || event.clientY > rect.bottom) onDismiss();
    }}
    onCancel={event => { event.preventDefault(); if (!busy) onDismiss(); }}>
    {children}
  </dialog>;
}

// Native popovers use the top layer, even inside a clipped or scrolling card.
// Tab follows the ordinary order of buttons in this disclosure.
export function RowActions({ label, children }: { label: string; children: ReactNode }) {
  const id = useId();
  const trigger = useRef<HTMLButtonElement>(null);
  const panel = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
  useLayoutEffect(() => {
    if (!open) return;
    const el = panel.current!;
    const anchor = trigger.current!;
    function position() {
      const box = anchor.getBoundingClientRect();
      const gap = 6;
      const top = box.bottom + gap + el.offsetHeight <= innerHeight
        ? box.bottom + gap : box.top - gap - el.offsetHeight;
      el.style.left = Math.max(gap, Math.min(innerWidth - el.offsetWidth - gap, box.right - el.offsetWidth)) + "px";
      el.style.top = Math.max(gap, top) + "px";
    }
    position();
    el.querySelector("button")?.focus({ preventScroll: true });
    window.addEventListener("resize", position);
    window.addEventListener("scroll", position, true);
    return () => {
      window.removeEventListener("resize", position);
      window.removeEventListener("scroll", position, true);
    };
  }, [open]);
  return <>
    <IconButton compact label={label} ref={trigger} popoverTarget={id} aria-expanded={open}>•••</IconButton>
    <div ref={panel} popover="auto" id={id} role="group" aria-label={label} className="ws-actions"
      onToggle={e => setOpen(e.newState === "open")}
      onBlur={e => {
        if (e.relatedTarget && !e.currentTarget.contains(e.relatedTarget)) e.currentTarget.hidePopover();
      }}
      onClick={e => {
        if (e.target instanceof Element && e.target.closest("button")) e.currentTarget.hidePopover();
      }}
      onKeyDown={e => {
        if (e.key === "Escape") {
          e.preventDefault();
          e.currentTarget.hidePopover();
          trigger.current?.focus();
        }
      }}>{children}</div>
  </>;
}
