"use client";

import { KeyboardEvent, PointerEvent as ReactPointerEvent, useRef } from "react";
import { useT } from "./lib/i18n";

/**
 * A draggable column divider that doubles as the column's collapse control.
 *
 * Dragging a panel to nothing hides it and leaves this behind as a slim edge
 * handle, so the layout has no separate show/hide buttons — the divider is the
 * whole control. It reports the offset from where a drag began rather than the
 * pointer position, so the caller clamps against its own layout and the handle
 * stays ignorant of the panels around it.
 */
export function Resizer({
  label,
  collapsed,
  toward,
  onExpand,
  onCollapse,
  onDragStart,
  onDelta,
  onStep,
  fixed = false,
  handleRef,
}: {
  label: string;
  collapsed: boolean;
  /** Which way the hidden panel reappears. */
  toward: "left" | "right";
  onExpand: () => void;
  onCollapse?: () => void;
  onDragStart: () => void;
  onDelta: (deltaX: number) => void;
  onStep: (deltaX: number) => void;
  /** A column of fixed width: the divider folds it and nothing else. */
  fixed?: boolean;
  /** The handle left behind when the column is folded. */
  handleRef?: React.RefObject<HTMLButtonElement | null>;
}) {
  const t = useT();
  const originRef = useRef<number | null>(null);

  if (collapsed) {
    return (
      <button
        ref={handleRef}
        type="button"
        className={`resizer-handle ${toward}`}
        onClick={onExpand}
        aria-label={t("resizer.show", { label })}
        title={t("resizer.show", { label })}
      >
        <span aria-hidden="true">{toward === "right" ? "›" : "‹"}</span>
      </button>
    );
  }

  function handlePointerDown(event: ReactPointerEvent<HTMLDivElement>) {
    if (event.button !== 0) return;
    originRef.current = event.clientX;
    onDragStart();
    event.currentTarget.setPointerCapture(event.pointerId);
  }

  function handlePointerMove(event: ReactPointerEvent<HTMLDivElement>) {
    if (originRef.current === null) return;
    onDelta(event.clientX - originRef.current);
  }

  function endDrag(event: ReactPointerEvent<HTMLDivElement>) {
    if (originRef.current === null) return;
    originRef.current = null;
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
  }

  function handleKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    const step = event.shiftKey ? 64 : 16;
    if (event.key === "ArrowLeft") onStep(-step);
    else if (event.key === "ArrowRight") onStep(step);
    else return;
    event.preventDefault();
  }

  return (
    <div
      className={fixed ? "resizer fixed" : "resizer"}
      role="separator"
      aria-orientation="vertical"
      aria-label={fixed ? label : t("resizer.resize", { label })}
      tabIndex={fixed ? undefined : 0}
      onPointerDown={fixed ? undefined : handlePointerDown}
      onPointerMove={fixed ? undefined : handlePointerMove}
      onPointerUp={fixed ? undefined : endDrag}
      onPointerCancel={fixed ? undefined : endDrag}
      onKeyDown={fixed ? undefined : handleKeyDown}
      onDoubleClick={fixed ? undefined : onExpand}
    >
      <i aria-hidden="true" />
      {onCollapse ? <button type="button" className="resizer-collapse" aria-label={t("resizer.hide", { label })} title={t("resizer.hide", { label })} onPointerDown={(event) => event.stopPropagation()} onDoubleClick={(event) => event.stopPropagation()} onClick={(event) => { event.stopPropagation(); onCollapse(); }}><span aria-hidden="true">{toward === "right" ? "‹" : "›"}</span></button> : null}
    </div>
  );
}
