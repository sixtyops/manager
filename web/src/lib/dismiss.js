// Svelte action: a press that starts and ends on a modal <dialog>'s backdrop
// asks it to close, the same path as Escape. Dialogs that block cancel while
// busy (preventDefault on `cancel`) stay open.
export function outside(rect, x, y) {
  return x < rect.left || x > rect.right || y < rect.top || y > rect.bottom;
}

// `blocked()` returning true ignores the press (e.g. unsaved typed input).
export function dismissOutside(dialog, blocked) {
  let armed = false;
  const hit = (event) =>
    event.target === dialog && outside(dialog.getBoundingClientRect(), event.clientX, event.clientY);
  const down = (event) => {
    armed = hit(event);
  };
  const up = (event) => {
    const dismiss = armed && hit(event);
    armed = false;
    if (!dismiss || !dialog.open || blocked?.()) return;
    if (dialog.requestClose) dialog.requestClose();
    else if (dialog.dispatchEvent(new Event('cancel', { cancelable: true }))) dialog.close();
  };
  dialog.addEventListener('pointerdown', down);
  dialog.addEventListener('pointerup', up);
  return {
    update(next) {
      blocked = next;
    },
    destroy() {
      dialog.removeEventListener('pointerdown', down);
      dialog.removeEventListener('pointerup', up);
    },
  };
}
