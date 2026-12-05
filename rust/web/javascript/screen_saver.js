import { createInvestAnimation } from "./lib/pixel/invest";
import { SCENES, themed } from "./controllers/pixel_scene_controller";
import { application } from "./controllers/application";

// D-SCREEN-SAVER: on the bots list, after the minutes the `screen_saver` cookie names (Settings menu; 1 unless set,
// "never" for none) without a move, a click, a key or a scroll, the bots page's astronaut walks in from the right and
// plants a garden along the window's bottom edge. A click, a key, a scroll or a touch ends it: the garden dithers out and
// the astronaut walks off; the idle wait starts over. The canvas hangs on <html>, outside the <body> Turbo replaces or
// morphs, so no render or broadcast touches it, and it takes no clicks: the one that ends it does what it always did.
// Not shown to a reader who asked for less motion.
const SCALE = 3;
const ACTIVE = ["pointermove", "pointerdown", "keydown", "wheel", "touchstart"];
const ENDING = new Set(["pointerdown", "keydown", "wheel", "touchstart", "scroll"]);

let last = Date.now(), timer = null, canvas = null, animation = null;

// The bots list, with or without a locale prefix and filters; not a bot's page.
const onBots = () => /^(\/[a-z]{2})?\/bots\/?$/.test(location.pathname);
const minutes = () => {
  const value = document.cookie.match(/(?:^|;\s*)screen_saver=([^;]*)/)?.[1];
  return value === "never" ? null : Number(value) || 1;
};

function arm() {
  clearTimeout(timer);
  timer = null;
  const wait = minutes();
  if (!wait || !onBots() || canvas || matchMedia("(prefers-reduced-motion: reduce)").matches) return;
  const left = last + wait * 60000 - Date.now();
  timer = setTimeout(() => (Date.now() - last >= wait * 60000 ? start() : arm()), Math.max(0, left));
}

function start() {
  timer = null;
  canvas = document.createElement("canvas");
  canvas.className = "screen-saver";
  canvas.setAttribute("aria-hidden", "true");
  document.documentElement.append(canvas);
  animation = createInvestAnimation(canvas, {
    scale: SCALE, palette: "mono", depthFront: 0, colors: themed(SCENES.invest.colors),
    width: Math.ceil(innerWidth / SCALE), enter: true,
  });
}

function end() {
  const leaving = canvas;
  animation.leave(() => {
    leaving.remove();
    if (canvas === leaving) { canvas = animation = null; arm(); }
  });
}

// Every visit ends in a load, a refresh broadcast to the list too: there the garden carries on. Away from the list it
// goes at once.
function loaded() {
  if (canvas && onBots()) return;
  animation?.destroy();
  canvas?.remove();
  canvas = animation = null;
  arm();
}

const active = (event) => {
  last = Date.now();
  if (canvas && ENDING.has(event.type)) end();
};
for (const type of ACTIVE) addEventListener(type, active, { capture: true, passive: true });
addEventListener("scroll", active, { capture: true, passive: true });
addEventListener("turbo:load", loaded);
addEventListener("turbo:submit-end", (event) => {
  if (event.detail.success && event.target.action?.endsWith("/settings/update_screen_saver")) {
    // The menu is drawn twice (the sidebar's and the phone's): the other copy shows the new choice too.
    const value = event.target.querySelector("input[name='screen_saver']")?.value;
    for (const form of document.querySelectorAll("form[data-screen-saver-switch]")) {
      if (form === event.target) continue;
      form.querySelector("input[name='screen_saver']").value = value;
      const segmented = form.querySelector("[data-controller~='segmented']");
      application.getControllerForElementAndIdentifier(segmented, "segmented")?.choose(value);
    }
    arm();
  }
});
