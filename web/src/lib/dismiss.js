// Svelte action: a press that starts and ends on a modal <dialog>'s backdrop
// asks it to close, the same path as Escape. Dialogs that block cancel while
// busy (preventDefault on `cancel`) stay open.
export function outside(rect, x, y) {
  return x < rect.left || x > rect.right || y < rect.top || y > rect.bottom;
}

export function dismissOutside(dialog) {
  let armed = false;
  const hit = (event) =>
    event.target === dialog && outside(dialog.getBoundingClientRect(), event.clientX, event.clientY);
  const down = (event) => {
    armed = hit(event);
  };
  const up = (event) => {
    const dismiss = armed && hit(event);
    armed = false;
    if (!dismiss || !dialog.open) return;
    if (dialog.requestClose) dialog.requestClose();
    else if (dialog.dispatchEvent(new Event('cancel', { cancelable: true }))) dialog.close();
  };
  dialog.addEventListener('pointerdown', down);
  dialog.addEventListener('pointerup', up);
  return {
    destroy() {
      dialog.removeEventListener('pointerdown', down);
      dialog.removeEventListener('pointerup', up);
    },
  };
}
