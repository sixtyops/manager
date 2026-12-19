import { activeChoice, trackPress } from './gesture';
import { SPRINGS, clamp, getGlassEngine, lerp, stepSpring, type GlassView, type Rgb } from './engine';

// Adapt the horizontal GlassLens optics from the revision and license in engine.ts.
const OPTION_UNITS = 80;
const OPTICS = (OPTION_UNITS * 1.35) / 120;

function paintTabs(nav: HTMLElement, origin: DOMRect, style: CSSStyleDeclaration) {
  const selected = style.getPropertyValue('--nav-active').trim();
  const through = style.getPropertyValue('--nav-through').trim() || selected;
  const trackColor = style.getPropertyValue('--nav-track').trim();
  const items = Array.from(nav.querySelectorAll('button'), (button) => {
    const icon = button.querySelector('svg');
    const label = button.querySelector('span:last-child')!;
    const style = getComputedStyle(button);
    return {
      icon: icon?.getBoundingClientRect(),
      path: icon && new Path2D(icon.querySelector('path')!.getAttribute('d')!),
      text: label.textContent!,
      label: label.getBoundingClientRect(),
      font: `${style.fontWeight} ${style.fontSize} ${style.fontFamily}`,
      color: style.getPropertyValue('--nav-label').trim(),
    };
  });
  function paint(ctx: CanvasRenderingContext2D, tint?: string) {
    ctx.save();
    ctx.translate(-origin.left, -origin.top);
    for (const item of items) {
      const { icon, label } = item;
      ctx.strokeStyle = ctx.fillStyle = tint ?? item.color;
      if (icon && item.path) {
        ctx.save();
        ctx.translate(icon.left, icon.top);
        ctx.scale(icon.width / 24, icon.height / 24);
        ctx.lineWidth = 1.8;
        ctx.lineCap = ctx.lineJoin = 'round';
        ctx.stroke(item.path);
        ctx.restore();
      }
      ctx.font = item.font;
      const metrics = ctx.measureText(item.text);
      const baseline =
        (label.height + metrics.fontBoundingBoxAscent - metrics.fontBoundingBoxDescent) / 2;
      ctx.fillText(item.text, label.left, label.top + baseline);
    }
    ctx.restore();
  }
  function reflect(ctx: CanvasRenderingContext2D, reach: number) {
    const track = nav.getBoundingClientRect();
    const style = getComputedStyle(nav);
    ctx.save();
    ctx.translate(-origin.left, -origin.top);
    ctx.fillStyle = style.getPropertyValue('--bg').trim();
    ctx.fillRect(
      origin.left - reach,
      origin.top - reach,
      origin.width + 2 * reach,
      origin.height + 2 * reach,
    );
    // Sample nearby surfaces without copying page text or form values.
    const seen = new Set<Element>();
    for (const { label } of items) {
      const layers = document.elementsFromPoint(label.left + label.width / 2, track.top - 12);
      for (const layer of layers.reverse()) {
        if (seen.has(layer) || !layer.closest('main')) continue;
        seen.add(layer);
        const rect = layer.getBoundingClientRect();
        ctx.fillStyle = getComputedStyle(layer).backgroundColor;
        ctx.fillRect(rect.left, rect.top, rect.width, rect.height);
      }
    }
    ctx.fillStyle = style.backgroundColor;
    ctx.beginPath();
    ctx.roundRect(track.left, track.top, track.width, track.height, parseFloat(style.borderRadius));
    ctx.fill();
    ctx.restore();
    paint(ctx);
  }
  let textureSize = '';
  function refract(back: CanvasRenderingContext2D, front: CanvasRenderingContext2D) {
    const size = [back.canvas.width, back.canvas.height, front.canvas.width, front.canvas.height].join(
      ',',
    );
    if (size === textureSize) return false;
    textureSize = size;
    back.fillStyle = trackColor;
    back.fillRect(0, 0, origin.width, origin.height);
    paint(back, through);
    paint(front, selected);
  }
  return { refract, reflect };
}

function fallback(lens: HTMLElement, distance: number) {
  return lens.animate(
    [
      { transform: `translateX(${distance}px)` },
      { transform: `translateX(${distance * 0.46}px) scale(1.16, 0.91)`, offset: 0.38 },
      { transform: 'scale(0.97, 1.03)', offset: 0.78 },
      { transform: 'none' },
    ],
    { duration: 360, easing: 'cubic-bezier(.32, 0, .22, 1)' },
  );
}

export function glassTabs(canvas: HTMLCanvasElement, tab: string) {
  const nav = canvas.parentElement!;
  const selected = () => nav.querySelector<HTMLButtonElement>(activeChoice)!;
  const reduce = matchMedia('(prefers-reduced-motion: reduce), (forced-colors: active)');
  const opaque = matchMedia('(prefers-reduced-transparency: reduce)');
  const position = { x: 0, v: 0 };
  const press = { x: 0, v: 0 };
  const bud = { x: 1, v: 0 };
  let held = false;
  let separate = false;
  let leaving = false;
  const width = { x: 0, v: 0 };
  let options: DOMRect[] = [];
  let canvasLeft = 0;
  let dragWidth: number | undefined;
  let current = selected();
  let engine: ReturnType<typeof getGlassEngine> | undefined;
  let animation: Animation | undefined;
  let target = 0;
  let targetWidth = 0;

  function stop() {
    animation?.cancel();
    animation = undefined;
    held = separate = leaving = false;
    dragWidth = undefined;
    bud.x = 1;
    bud.v = 0;
    delete nav.dataset.glass;
    delete nav.dataset.fallback;
    view.lens = () => null;
    view.visible = false;
    position.v = width.v = press.x = press.v = 0;
  }

  const view: GlassView = {
    canvas,
    ctx: canvas.getContext('2d')!,
    visible: false,
    dirty: false,
    choices: false,
    step(dt, still) {
      if (!view.visible) return false;
      if (still) {
        stop();
        return false;
      }
      const moving = dragWidth === undefined && stepSpring(position, target, SPRINGS.slide, dt);
      const resizing = stepSpring(
        width,
        dragWidth ?? targetWidth,
        dragWidth === undefined ? SPRINGS.slide : SPRINGS.drag,
        dt,
      );
      const sliding = !held && !leaving && Math.abs(position.x - target) > targetWidth * 0.06;
      const swelling = stepSpring(press, held || leaving ? 1 : sliding ? 0.16 : 0, SPRINGS.press, dt);
      const growing = stepSpring(bud, leaving ? 0 : 1, SPRINGS.press, dt);
      const active = moving || resizing || swelling || growing;
      if ((leaving && bud.x < 0.02) || (!held && !active && !engine!.lit(view))) stop();
      return active;
    },
    lens: () => null,
    drawn() {
      if (!nav.hasAttribute('data-glass')) nav.dataset.glass = '';
    },
    lost() {
      stop();
      engine?.remove(view);
      engine = null;
    },
  };

  function start(previous: DOMRect) {
    if (reduce.matches || opaque.matches) return;
    const lens = current.querySelector<HTMLElement>('.nav-lens')!;
    const rect = lens.getBoundingClientRect();
    if (engine === undefined && view.ctx) {
      try {
        engine = getGlassEngine();
        engine?.add(view);
      } catch {
        engine = null;
      }
    }
    const box = canvas.getBoundingClientRect();
    const track = nav.getBoundingClientRect();
    options = Array.from(nav.querySelectorAll('button'), (button) => button.getBoundingClientRect());
    canvasLeft = box.left;
    targetWidth = rect.width;
    if (!view.visible) {
      position.x = previous.left - box.left + previous.width / 2;
      width.x = previous.width;
    }
    target = rect.left - box.left + rect.width / 2;
    if (!engine) return;
    const cy = rect.top - box.top + rect.height / 2;
    const rgb = (css: string) => engine!.resolveColor(css).slice(0, 3) as Rgb;
    const style = getComputedStyle(nav);
    const stacked = getComputedStyle(current).display === 'grid';
    function readTheme() {
      return {
        scheme: style.colorScheme,
        color: rgb(getComputedStyle(lens).backgroundColor),
        surface: rgb(style.getPropertyValue('--bg').trim()),
        paint: paintTabs(nav, box, style),
      };
    }
    let theme = readTheme();

    view.lens = () => {
      if (theme.scheme !== style.colorScheme) theme = readTheme();
      const { color, surface, paint } = theme;
      const scale = clamp(bud.x, 0, 1.15);
      if (scale < 0.02) return null;
      const p = clamp(press.x, -0.12, 1.15);
      const pc = clamp(press.x);
      const frost = 1 - pc;
      return {
        left: box.left - track.left,
        top: box.top - track.top,
        width: box.width,
        height: box.height,
        unit: (rect.height / OPTION_UNITS) * scale,
        cx: position.x,
        cy,
        hx: (width.x / 2) * (1 + 0.12 * p) * scale,
        hy: (rect.height / 2) * (1 + 0.29 * p) * scale,
        radius: 999,
        bodyX: 0,
        bevel: lerp(OPTION_UNITS * 0.42, 62 * OPTICS, pc),
        shadow: 0.12 * lerp(0.55, 1, pc),
        shadowSoftness: 34 * OPTICS * lerp(0.6, 1, pc),
        shadowOffset: 22 * OPTICS * lerp(0.5, 1, pc),
        strength: pc,
        color,
        surface,
        edgeClear: 0,
        reflection: { height: rect.height, paint: paint.reflect },
        refraction: {
          paint: paint.refract,
          refract: lerp(6, stacked ? 16 : 37, pc) * OPTICS * lerp(0.06, 1, pc),
          magnify: 0.09 * pc,
          dispersion: 0.045 * pc,
          blurCenter: lerp(0.35, 4, frost),
          blurEdge: lerp(2.2, 4, frost),
          frost,
        },
        cursorLight: true,
        pointerLight: true,
        screenX: box.left + position.x,
        screenY: box.top + cy,
      };
    };
    view.visible = view.dirty = true;
    engine.wake();
  }

  function follow(x: number) {
    if (!held) return;
    const first = options[0];
    const last = options[options.length - 1];
    const center = clamp(x, first.left + first.width / 2, last.left + last.width / 2);
    position.x = center - canvasLeft;
    position.v = 0;
    dragWidth = (options.find((rect) => center <= rect.right) ?? last).width;
    if (!engine) {
      if (animation) animation.currentTime = center - first.left;
      return;
    }
    view.repaint = true;
    engine!.wake();
  }

  function slideFallback(distance: number) {
    nav.dataset.fallback = 'slide';
    animation = fallback(current.querySelector<HTMLElement>('.nav-lens')!, distance);
    animation.onfinish = (event) => {
      if (event.target === animation) delete nav.dataset.fallback;
    };
  }

  function open(x: number, other: boolean) {
    if (leaving) stop();
    const resting = !view.visible;
    if (reduce.matches || opaque.matches) return;
    const origin = current.getBoundingClientRect();
    start(origin);
    held = true;
    if (!engine) {
      animation?.cancel();
      nav.dataset.fallback = 'drag';
      const left = options[0].left;
      const span = nav.clientWidth;
      const offset = left - origin.left - origin.width / 2;
      animation = current
        .querySelector<HTMLElement>('.nav-lens')!
        .animate(
          [{ transform: `translateX(${offset}px)` }, { transform: `translateX(${offset + span}px)` }],
          { duration: span, fill: 'both' },
        );
      animation.pause();
      follow(other ? x : origin.left + origin.width / 2);
      return;
    }
    if (other) {
      follow(x);
      if (resting) {
        separate = true;
        animation = current
          .querySelector<HTMLElement>('.nav-lens')!
          .animate([{ opacity: 1 }, { opacity: 0 }], {
            duration: 140,
            easing: 'ease-out',
            fill: 'both',
          });
        width.x = dragWidth!;
        width.v = 0;
        bud.x = 0;
        press.x = 1;
      }
    }
  }

  function release(cancelled: boolean) {
    if (!held) return;
    held = false;
    if (!engine) {
      animation?.cancel();
      slideFallback(position.x - target);
      dragWidth = undefined;
      return;
    }
    if (cancelled && separate) {
      leaving = true;
      animation?.reverse();
    }
    if (!leaving) dragWidth = undefined;
    separate = false;
    engine!.wake();
  }

  const gesture = trackPress(nav, open, follow, release);

  function update(next: string) {
    if (next === tab) return;
    tab = next;
    gesture.cancel();
    if (leaving) stop();
    const previous = current.getBoundingClientRect();
    const from =
      animation && !engine && animation.playState !== 'finished'
        ? position.x + canvasLeft
        : previous.left + previous.width / 2;
    animation?.cancel();
    animation = undefined;
    current = selected();
    if (reduce.matches || opaque.matches) return;
    start(previous);
    if (!engine) slideFallback(from - (target + canvasLeft));
  }

  function reset() {
    gesture.cancel();
    stop();
  }

  const resize = new ResizeObserver(reset);
  resize.observe(nav);
  reduce.addEventListener('change', reset);
  opaque.addEventListener('change', reset);
  return {
    update,
    destroy() {
      gesture.destroy();
      stop();
      resize.disconnect();
      reduce.removeEventListener('change', reset);
      opaque.removeEventListener('change', reset);
      engine?.remove(view);
    },
  };
}
