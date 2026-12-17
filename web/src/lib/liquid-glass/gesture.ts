export const activeChoice = 'button[aria-current],button[aria-pressed="true"]';

// A tap keeps native button activation. A drag commits one choice on release.
export function trackPress(
  nav: HTMLElement,
  open: (x: number, separate: boolean) => void,
  follow: (x: number) => void,
  release: (cancelled: boolean) => void,
) {
  const listeners = new AbortController();
  const { signal } = listeners;
  let pointer: number | undefined;
  let startX = 0;
  let timer = 0;
  let moved = false;
  let blockClick = false;

  function finish(cancelled: boolean) {
    if (pointer === undefined) return;
    clearTimeout(timer);
    timer = 0;
    blockClick = moved || cancelled;
    pointer = undefined;
    release(cancelled);
  }

  function cancel() {
    finish(true);
  }

  function down(event: PointerEvent) {
    if (!event.isPrimary || event.button !== 0 || pointer !== undefined) return;
    blockClick = false;
    const button = event.target instanceof Element && event.target.closest('button');
    if (!button || button.matches(':disabled')) return;
    pointer = event.pointerId;
    startX = event.clientX;
    moved = false;
    if (button.matches(activeChoice)) {
      open(startX, false);
      return;
    }
    timer = window.setTimeout(() => {
      timer = 0;
      open(startX, true);
    }, 100);
  }

  function move(event: PointerEvent) {
    if (event.pointerId !== pointer) return;
    if (!moved && Math.abs(event.clientX - startX) < 4) return;
    if (!moved) {
      moved = true;
      if (nav.isConnected && event.buttons) nav.setPointerCapture(event.pointerId);
      if (timer) {
        clearTimeout(timer);
        timer = 0;
        open(event.clientX, true);
      }
    }
    follow(event.clientX);
  }

  function up(event: PointerEvent) {
    if (event.pointerId !== pointer) return;
    const { clientX: x, clientY: y } = event;
    const box = nav.getBoundingClientRect();
    if (x < box.left || x > box.right || y < box.top || y > box.bottom) {
      cancel();
      return;
    }
    const drag = moved;
    finish(false);
    if (drag) {
      const buttons = Array.from(nav.querySelectorAll('button'));
      const distance = (button: HTMLButtonElement) => {
        const rect = button.getBoundingClientRect();
        return Math.abs(x - rect.left - rect.width / 2);
      };
      const choice = buttons.reduce((a, b) => (distance(a) < distance(b) ? a : b));
      if (!choice.matches(activeChoice)) choice.click();
    }
  }

  nav.addEventListener('pointerdown', down, { signal });
  window.addEventListener('pointermove', move, { signal });
  window.addEventListener('pointerup', up, { signal });
  window.addEventListener(
    'pointercancel',
    (event) => {
      if (event.pointerId === pointer) cancel();
    },
    { signal },
  );
  window.addEventListener('blur', cancel, { signal });
  window.addEventListener(
    'keydown',
    (event) => {
      if (event.key === 'Escape') cancel();
    },
    { signal },
  );
  nav.addEventListener(
    'click',
    (event) => {
      if (blockClick && event.detail > 0) {
        event.preventDefault();
        event.stopPropagation();
      }
    },
    { capture: true, signal },
  );
  return { cancel, destroy: () => listeners.abort() };
}
