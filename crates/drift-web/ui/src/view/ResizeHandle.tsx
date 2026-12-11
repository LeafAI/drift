import { useState } from "react";

interface Props {
  side: "left" | "right";
  label: string;
  value: number;
  min: number;
  max: number;
  onStart(): number;
  onMove(startValue: number, deltaX: number): void;
  onEnd(): void;
  onStep(delta: number): void;
  onReset(): void;
}

export function ResizeHandle({ side, label, value, min, max, onStart, onMove, onEnd, onStep, onReset }: Props) {
  const [dragging, setDragging] = useState(false);

  function handlePointerDown(e: React.PointerEvent<HTMLDivElement>) {
    if (e.button !== 0) return;
    e.preventDefault();
    const startX = e.clientX;
    const startValue = onStart();
    setDragging(true);
    document.body.classList.add("resizing");

    const move = (ev: PointerEvent) => {
      onMove(startValue, ev.clientX - startX);
    };
    const up = () => {
      setDragging(false);
      document.body.classList.remove("resizing");
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
      window.removeEventListener("pointercancel", up);
      onEnd();
    };

    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
    window.addEventListener("pointercancel", up);
  }

  function handleKeyDown(e: React.KeyboardEvent<HTMLDivElement>) {
    const step = e.shiftKey ? 32 : 16;
    if (e.key === "ArrowLeft") {
      e.preventDefault();
      onStep(side === "left" ? -step : step);
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      onStep(side === "left" ? step : -step);
    } else if (e.key === "Home") {
      e.preventDefault();
      onReset();
    }
  }

  return (
    <div
      role="separator"
      aria-orientation="vertical"
      aria-label={label}
      aria-valuemin={min}
      aria-valuemax={max}
      aria-valuenow={value}
      tabIndex={0}
      className={`resizer resizer-${side}${dragging ? " dragging" : ""}`}
      onPointerDown={handlePointerDown}
      onDoubleClick={onReset}
      onKeyDown={handleKeyDown}
    />
  );
}
