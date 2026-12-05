import { morphChildren, morphElements } from "@hotwired/turbo";

// A revisit of a bot page renders twice: Turbo's cached copy first (the preview), then the page the
// server answers with. Replacing the preview with that answer threw away everything the preview had
// just built — the chart above all, drawn again from scratch. This render alone morphs instead: the
// one answering the preview on screen, of the same visit and the same bot. Every other render —
// another page, a refresh, a first visit, Back — is Turbo's own replace.
//
// The page that answers a display-currency change morphs too: only its figures changed, and a replace
// would move the open settings menu (turbo-permanent) into the new body, which replays its zoom-in and
// measures the currency chip mid-zoom. There nearly every element differs, so swapping whatever differs
// would rebuild the page under the reader: a wrapper is morphed into instead, and a frame that loads
// itself is kept as it stands (see `settle`).
//
// Inside the morph, an element whose behaviour is set when it connects (a Stimulus controller, a
// frame that still has to load, a stream subscription) is either kept, when the server sent it
// exactly as it stands, or swapped whole for the new one, as a replace would. So no controller has
// to know about morphing; the chart chooses to (bot/chart_controller.js).

let visits = 0;
// The preview this page's next render may morph: { visit, bot }. Consumed by that render, and cleared
// by any other visit — a navigation that overtakes the preview must not morph into it.
let preview = null;
let swaps = null;
// Only in a currency morph: wrappers whose children are morphed after it ([node, next]), their own
// attributes left as the page set them.
let wrappers = null;
// The visit that follows an accepted display-currency change: true until it starts, then its number.
let currency = null;

addEventListener("turbo:submit-end", (event) => {
  if (event.detail.success && event.target.action?.endsWith("/settings/update_display_currency")) currency = true;
});

// The bot a body shows, by the id of its columns (dom_id(bot, :columns)); null off a bot page.
const botOf = (body) => body.querySelector("turbo-frame#bot .columns[id]")?.id ?? null;

addEventListener("turbo:visit", () => {
  visits += 1;
  preview = null;
  currency = currency === true ? visits : null;
});

addEventListener("turbo:render", () => {
  const bot = botOf(document.body);
  preview = document.documentElement.hasAttribute("data-turbo-preview") && bot ? { visit: visits, bot } : null;
});

addEventListener("turbo:before-render", (event) => {
  const eligible = preview;
  preview = null;
  // Turbo marks <html> for an incoming preview before this event: a preview never morphs.
  if (document.documentElement.hasAttribute("data-turbo-preview")) return;
  const revisit = eligible && eligible.visit === visits && botOf(event.detail.newBody) === eligible.bot;
  if (!revisit && currency !== visits) return;

  // The renderer still runs Bardo around `render`, and Bardo moving permanent nodes behind a morph
  // leaves a clone beside the original. With their twins unmarked its map is empty; the morph itself
  // never touches a permanent node, as in Turbo's own morphing renderer.
  for (const node of event.detail.newBody.querySelectorAll("[id][data-turbo-permanent]")) {
    if (document.getElementById(node.id)?.hasAttribute("data-turbo-permanent")) node.removeAttribute("data-turbo-permanent");
  }
  const gentle = !revisit;
  event.detail.render = (current, next) => {
    swaps = [];
    wrappers = gentle ? [] : null;
    try {
      morphElements(current, next);
      // A wrapper's children may hold wrappers of their own: they join the queue as they are met.
      for (let i = 0; wrappers && i < wrappers.length; i++) morphChildren(...wrappers[i]);
    } finally {
      const queued = swaps;
      swaps = wrappers = null;
      for (const [node, replacement] of queued) node.replaceWith(replacement);
    }
  };
});

// Bubbling: an element that morphs itself has already said so (preventDefault) on its own listener.
addEventListener("turbo:before-morph-element", (event) => {
  const { currentElement: node, newElement: next } = event.detail;
  if (!swaps || event.defaultPrevented || !next) return;

  const verdict = settle(node, next);
  if (verdict === "morph") return;
  if (verdict === "hold") {
    // The broadcast replaces it by id, which takes it out of the page; one that never comes gets the loader.
    setTimeout(() => node.isConnected && node.replaceWith(next), 5000);
  }
  if (verdict === "children") {
    adopt(node, next);
    wrappers.push([node, next]);
  }

  event.preventDefault();
  if (verdict === "swap") swaps.push([node, next]);
});

// "morph": an ordinary element. "keep": leave it as it stands. "swap": replace it after the morph.
// Currency only: "children" keeps the element's own attributes and morphs what is inside it; "hold" keeps it
// until a broadcast replaces it, or for five seconds.
function settle(node, next) {
  // The root: morphed, so <body>'s own controllers stay connected (they only listen on the document).
  if (node === document.body) return "morph";
  if (wrappers) {
    // A frame that loads itself (the bot chart, a list's pager) shows nothing in the display currency: the
    // chart is drawn in the bot's quote, the orders in theirs. A fresh copy would stand blank until it loaded,
    // and a pager would deal its first page out again; kept, it carries on from where it stands.
    if (node.localName === "turbo-frame" && next.hasAttribute("src")) return "keep";
    // Figures the server has not worked out in the new currency yet come as a loader (a tile's P/L, the
    // headline's sweep) or not at all (a bot's assets table), and the broadcast asked for on connect brings them
    // a moment later, replacing the element by its id. Until then the old ones stand, in their own currency's
    // sign, rather than blinking out and back and moving the page under the reader.
    if (node.id && unready(node, next)) return "hold";
    // A controller that draws itself and nothing else (the rules page's pixel scene): every attribute the server
    // sent still stands, and the rest (its size) it set itself. Swapped, it would start its drawing over.
    if (node.hasAttribute("data-controller") && !next.childElementCount && !node.childElementCount
        && next.getAttributeNames().every((name) => name === "class" || name === "style" || node.getAttribute(name) === next.getAttribute(name))) return "keep";
    // Nothing to read differently: a controller whose text and attributes stand as they were (a rule's form, its
    // CSRF token and the sections its controller opened aside) keeps the state the reader left it in.
    if (node.hasAttribute("data-controller") && sameAttributes(node, next, ["class", "style"]) && text(node) === text(next)) return "keep";
    // What the server sends empty and the page filled since (a list streamed in by id): kept, not emptied.
    if (node.id && !next.childElementCount && node.childElementCount && !node.hasAttribute("data-controller")) return "keep";
    // A wrapper (the bot grid, a bot's columns, a table with its pager): swapped, it would rebuild everything
    // inside. It takes the server's attributes in place instead (Stimulus connects a controller added to it and
    // hands changed values to the ones it has) and its children are morphed, each settled on its own.
    if (node.hasAttribute("data-controller") && !node.isEqualNode(next) && node.querySelector("[data-controller], turbo-frame")) {
      return "children";
    }
  }
  if (node.localName === "turbo-cable-stream-source") {
    // `connected` is the subscription's state, not its identity.
    return sameAttributes(node, next, ["connected"]) ? "keep" : "swap";
  }
  if (node.localName === "turbo-frame") {
    // The server says this frame still has to load: what a past load left in it is no proof of
    // what it would load now (fresh figures, balances hidden since), so it loads again.
    if (next.hasAttribute("src")) return "swap";
    // The server's frame has nothing to load: a src left behind by a past navigation (the bot
    // switcher, a chart that came through its lazy frame) is history, and dropping it loads nothing.
    return node.hasAttribute("data-controller") ? swapUnlessEqual(node, next) : "morph";
  }
  if (node.hasAttribute("data-controller")) return swapUnlessEqual(node, next);
  return "morph";
}

const LOADER = ".loader, .loader--small, [class*='__loading']";
const text = (element) => element.textContent.replace(/\s+/g, " ").trim();
// The closest element with an id around `inner`, up to `root`.
const owner = (inner, root) => inner.parentElement.closest("[id]") ?? root;

// `next` is `node` before its figures are ready: a loader where the page has none, or something with an id the page
// shows and the server left out. Only where `node` is the element with an id nearest to it, which is what the
// broadcast that brings the figures replaces.
function unready(node, next) {
  const ownLoader = [...next.querySelectorAll(LOADER)].some((loader) => owner(loader, next) === next);
  if (ownLoader && !node.querySelector(LOADER)) return true;
  return [...node.querySelectorAll("[id]")].some((inner) => owner(inner, node) === node && !next.querySelector(`#${CSS.escape(inner.id)}`));
}

// The server's attributes onto an element kept in place, but for its class and style: those its controller set.
function adopt(node, next) {
  const own = (name) => name === "class" || name === "style";
  for (const name of node.getAttributeNames()) if (!own(name) && !next.hasAttribute(name)) node.removeAttribute(name);
  for (const name of next.getAttributeNames()) {
    if (!own(name) && node.getAttribute(name) !== next.getAttribute(name)) node.setAttribute(name, next.getAttribute(name));
  }
}

const swapUnlessEqual = (node, next) => (node.isEqualNode(next) ? "keep" : "swap");

function sameAttributes(node, next, ignored) {
  const names = (element) => element.getAttributeNames().filter((name) => !ignored.includes(name)).sort();
  const ours = names(node);
  const theirs = names(next);
  return ours.length === theirs.length && ours.every((name, i) => name === theirs[i] && node.getAttribute(name) === next.getAttribute(name));
}
