const motion = matchMedia(
  '(prefers-reduced-motion: no-preference) and (any-hover: hover) and (forced-colors: none)',
);
const highlights = new WeakMap<Element, Animation>();

export function followGloss(event: PointerEvent) {
  if (!motion.matches || event.pointerType !== 'mouse' || event.buttons) return;
  const button =
    event.target instanceof Element &&
    event.target.closest(
      '.glass-tabs button, .action, .danger, .auth-card button, .chips button, .week button, .window',
    );
  if (!button || button.matches(':disabled')) return;

  let highlight = highlights.get(button);
  if (!highlight) {
    highlight = button.animate([{ backgroundPosition: '100% 80%' }, { backgroundPosition: '0% 80%' }], {
      pseudoElement: '::after',
      duration: 1000,
      fill: 'both',
    });
    highlight.pause();
    highlights.set(button, highlight);
  }
  const { left, width } = button.getBoundingClientRect();
  highlight.currentTime = ((event.clientX - left) / width) * 1000;
}
