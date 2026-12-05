import { Controller } from "@hotwired/stimulus";

// The segmented control: moves the chip to the selected option and tells whoever is listening.
//
// It owns the CHIP and the SELECTED state, nothing else. Consumers listen for the
// `segmented:change` event it dispatches and act on `detail.value` — the chart redraws, the
// order list re-filters, and a link-based group just navigates, because clicks are never
// intercepted here.
//
// One measurement path for both sizings: the chip takes the selected option's own left and
// width, which is what makes the FLUID variant work and costs the EQUAL one nothing.
//
// When the options outgrow the room the parent gives them the whole thing folds into a menu —
// same track, same chip, now holding the selected label alone. That is measured rather than
// keyed to a breakpoint: the labels are translated and the option count depends on the data, so
// the width at which it stops fitting is not a number anyone could write down.
//
// The trailing action can carry a list of its own. Expanded that list is a box hanging off the
// action; collapsed it is the dropdown's second pane, which slides in over the options and back
// out again — one box, two panes, so the reader never loses the thing they opened.
//
// Given a `data-segmented-key` it also REMEMBERS: the last choice comes back on the next visit,
// through the same select path a click takes, so every consumer hears about it the only way it
// knows how. Naming the key is what opts a control in — see the partial for why a control gets
// one or does not.

// Where every chip on the page stood the instant Turbo swapped the page out, by its options. A
// link group's new page brings a new control, and its first placement is the un-animated one —
// so a page that arrives fast (a cached preview lands within milliseconds of the click) would cut
// the slide off and drop the chip at the end of it. Picking up from here, the new control
// finishes the slide the old one started. Cleared on every swap: only the page just left counts.
//
// Keyed by the option values, not the label: labels repeat ("All" names the venue switch and the
// date range on the same page), and a chip handed the other group's position slides in from it.
const handoffs = new Map();
const identity = (control) =>
  [...control.querySelectorAll("[data-segmented-target='option']")].map((option) => option.dataset.value).join();
document.addEventListener("turbo:before-render", () => {
  handoffs.clear();
  document.querySelectorAll(".segmented:not(.segmented--collapsed)").forEach((control) => {
    const thumb = control.querySelector(".segmented__thumb");
    if (!thumb?.style.width) return;
    const track = control.getBoundingClientRect();
    const rect = thumb.getBoundingClientRect();
    handoffs.set(identity(control), { left: rect.left - track.left, width: rect.width });
  });
});

export default class extends Controller {
  static targets = ["thumb", "option", "dropdown"];

  connect() {
    this.dismiss = (event) => {
      if (event.key !== "Escape" && this.element.contains(event.target)) return;
      // Escape is dismissed from the keyboard, with the cursor inside the very thing about to be
      // hidden, so it has to be handed back somewhere visible. A click elsewhere has already put
      // the cursor where the reader wanted it, and taking it back would be the rude version.
      const stranded = event.key === "Escape" && this.element.contains(document.activeElement);
      this.#close();
      if (stranded) this.#action?.focus();
    };
    // Turbo restores the DOM exactly as it was cached — open menu, slid pane, measured height and
    // all. A menu the reader left open on the page they navigated away from is not a state to
    // come back into, and #layout only resets it when the fold itself changes.
    this.#close();
    // A link group's pressed option is only the click's, and Turbo snapshots the page AFTER the
    // click — so the cached copy of a page has the chip on the option that was clicked away TO,
    // and previewing it puts the chip on the wrong venue before the real page moves it back.
    // aria-current is the server's answer for this page, and it is the one that stands.
    if (this.optionTargets.some((option) => option.href)) {
      this.optionTargets.forEach((option) => option.classList.toggle("is-on", option.getAttribute("aria-current") === "page"));
    }
    if (this.#frameId) this.#frameConnect();

    // The chip is measured in pixels, so anything that reflows a label has to re-measure it.
    // A ResizeObserver on the options catches every cause at once — the container resizing, a
    // longer label in another locale, and above all the webfont swap: `document.fonts.ready`
    // resolves before the relayout, which leaves a chip sized to the fallback face sitting
    // over a narrower option. It also fires once on observe, which is the first placement.
    this.observer = new ResizeObserver(() => this.#layout());
    this.optionTargets.forEach((option) => this.observer.observe(option));
    // The room is the PARENT's, never the control's own: once collapsed the control is only as
    // wide as its trigger, and a control measuring itself would never learn that it fits again.
    // Its SIBLINGS too: a row can run out of room without the row changing size, when whatever
    // shares it grows instead — and a control watching only the parent never hears about that.
    [this.element.parentElement, ...this.element.parentElement.children].forEach((box) => this.observer.observe(box));

    // Last, so the click it may fire lands on a control that is wired and measured.
    this.#restore();
  }

  disconnect() {
    this.observer?.disconnect();
    this.#listen(false);
    clearTimeout(this.timer);
    Object.entries(this.frameEvents || {}).forEach(([name, handler]) => document.removeEventListener(name, handler));
  }

  // Opening is the collapsed control's only job. A click on anything inside is that control's
  // own business — this only decides what happens to the box behind it.
  toggle(event) {
    if (!this.#collapsed) return;
    // The action slides the box to its own list and back slides it home. Both leave it open.
    if (event.target.closest(".segmented__option--action, .segmented__back")) return;
    // Everything else in here navigates, so the box has done its job.
    if (event.target.closest(".segmented__option, .dropdown__item")) return this.#close();

    this.element.classList.toggle("is-open");
    this.#listen(this.element.classList.contains("is-open"));
    this.#size();
  }

  // The action OPENS its list rather than following its href — and puts it away again, because
  // the control the reader opened it with is the one they reach for to close it.
  open(event) {
    event.preventDefault();
    if (this.element.classList.contains("is-submenu")) return this.back();

    this.element.classList.add("is-submenu");
    // Expanded, that list is a box of its own, so the options menu has nothing to do with it.
    if (!this.#collapsed) this.element.classList.remove("is-open");
    event.currentTarget.setAttribute("aria-expanded", "true");
    this.#listen(true);
    this.#size();
  }

  // Back to the options. Focus comes with it: the pane it was in is only slid out of sight, and
  // a cursor parked there is one the reader cannot see. Dismissing still listens while the
  // options menu itself is open — closing the list is not closing the menu.
  back() {
    this.element.classList.remove("is-submenu");
    this.#action?.setAttribute("aria-expanded", "false");
    this.#listen(this.element.classList.contains("is-open"));
    this.#size();
    this.#action?.focus();
  }

  // No preventDefault: a link-based group must still navigate. For those the class change is
  // just the pressed state until the new page arrives with its own selection — which is why a
  // MODIFIED click is ignored: it opens a new tab and leaves this page as it was, so moving the
  // chip would put it on an option aria-current still says is not the one.
  select(event) {
    this.cleared = false;
    const chosen = event.currentTarget;
    if (chosen.href && (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey || event.button > 0)) return;
    if (this.#frameId && chosen.href) {
      // A link that opens something else (a broken venue's key form, in the modal) selects nothing.
      if (chosen.closest("[data-turbo-frame]")?.dataset.turboFrame !== this.#frameId) return;
      if (this.pending) {
        event.preventDefault();
        this.queued = chosen;
      } else {
        this.#begin();
      }
    }
    this.optionTargets.forEach((option) => {
      const on = option === chosen;
      option.classList.toggle("is-on", on);
      if (option.hasAttribute("role")) {
        option.setAttribute("aria-checked", String(on));
        option.tabIndex = on ? 0 : -1;
      }
    });
    this.#layout();
    this.#remember(chosen.dataset.value);
    this.dispatch("change", { detail: { value: chosen.dataset.value } });
  }

  // Selects the option whose value is `value` without announcing a change: a choice the server refused is put back
  // (form--segmented-field), and announcing it would send it again.
  choose(value) {
    const chosen = this.optionTargets.find((option) => option.dataset.value === value);
    if (!chosen) return;
    this.optionTargets.forEach((option) => {
      const on = option === chosen;
      option.classList.toggle("is-on", on);
      if (option.hasAttribute("role")) {
        option.setAttribute("aria-checked", String(on));
        option.tabIndex = on ? 0 : -1;
      }
    });
    this.#layout();
    this.#remember(value);
  }

  // No option holds any more: the state a consumer draws has left them all (the chart's range, once a zoom or a pan
  // has moved the view off its preset). Expanded, no chip; collapsed, the trigger names the control. Choosing an option
  // ends it.
  clear() {
    this.cleared = true;
    this.optionTargets.forEach((option, i) => {
      option.classList.remove("is-on");
      if (option.hasAttribute("role")) {
        option.setAttribute("aria-checked", "false");
        option.tabIndex = i === 0 ? 0 : -1;
      }
    });
    this.#layout();
  }

  // --- frame mode ---------------------------------------------------------------------
  //
  // A link group given `data-segmented-frame` (3.0, Rust only) loads its options into that frame,
  // and the control itself stays: nothing rebuilds it, so the chip just slides. What that costs is
  // that the page's own answer no longer arrives with it, so this keeps three things true itself.
  //
  // ONE NAVIGATION AT A TIME. Two frame visits in flight share Turbo's per-frame state — the
  // history entry, the snapshot of the page left, the completion callback — and an older response
  // already read still renders after a newer click. So a click while one is pending only moves the
  // chip and is remembered; when the pending one completes, the last remembered is sent. Rapid
  // clicks become the one in flight, then the last.
  //
  // aria-current IS THE PAGE'S ANSWER. Turbo snapshots the page left for Back after this click,
  // and connect() restores the selection from aria-current, so it moves only once the frame has
  // rendered the scope it names — never on the click.
  //
  // COMPLETION is the first turbo:load after the frame's render: Turbo ends an advancing frame
  // visit with a page visit that records the history entry and the snapshot, and that fires it.
  // A frame visit that never gets there within five seconds is abandoned for a whole-page visit
  // rather than declared done — and abandoned for good: its response, should it still arrive, is
  // refused before Turbo handles it, so it can neither render nor take the history from that visit.

  get #frameId() {
    return this.element.dataset.segmentedFrame;
  }

  get #frame() {
    return document.getElementById(this.#frameId);
  }

  #frameConnect() {
    // Turbo files a page's snapshot under the last WHOLE page it rendered, and a frame visit is not
    // one: after two venue switches the first venue's entry holds a later venue's page, and Back
    // restores the wrong scope under the right URL. Uncached, Back fetches the page its URL names.
    Turbo.cache.exemptPageFromCache();
    // A page restored from a snapshot taken mid-navigation carries the marker with nothing running.
    this.#frame?.removeAttribute("data-segmented-pending");
    this.pending = false;
    this.queued = null;
    this.abandoned = false;
    const ours = (event) => event.target === this.#frame;
    this.frameEvents = {
      "turbo:before-fetch-response": (event) => {
        if (ours(event) && this.abandoned) event.preventDefault();
      },
      "turbo:frame-render": (event) => {
        if (!ours(event)) return;
        this.rendered = true;
        this.#commit(event.detail.fetchResponse.location);
      },
      "turbo:load": () => {
        if (this.pending && this.rendered) this.#complete();
      },
      // A network failure: the chip goes back to the scope still shown, unless another was chosen
      // meanwhile, which is sent next.
      "turbo:fetch-request-error": (event) => {
        if (!ours(event) || !this.pending) return;
        if (!this.queued) this.#pressCurrent();
        this.#complete();
      },
      // A response without the frame (a redirect, an error page) is a page of its own: shown whole,
      // as Turbo documents, and nothing more is sent from a page that is leaving.
      "turbo:frame-missing": (event) => {
        if (!ours(event)) return;
        event.preventDefault();
        clearTimeout(this.timer);
        this.queued = null;
        event.detail.visit(event.detail.response);
      },
    };
    Object.entries(this.frameEvents).forEach(([name, handler]) => document.addEventListener(name, handler));
  }

  #begin() {
    this.pending = true;
    this.rendered = false;
    this.#frame?.setAttribute("data-segmented-pending", "");
    clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      const last = this.queued || this.optionTargets.find((option) => option.classList.contains("is-on"));
      this.queued = null;
      this.abandoned = true;
      if (last) Turbo.visit(last.href);
    }, 5000);
  }

  #commit(location) {
    const shown = this.optionTargets.find((option) => new URL(option.href, document.baseURI).href === location?.href);
    if (!shown) return;
    this.optionTargets.forEach((option) => {
      if (option === shown) option.setAttribute("aria-current", "page");
      else option.removeAttribute("aria-current");
    });
    if (!this.queued) this.#pressCurrent();
  }

  #complete() {
    clearTimeout(this.timer);
    this.pending = false;
    this.rendered = false;
    const next = this.queued;
    this.queued = null;
    if (next && next.getAttribute("aria-current") !== "page") {
      this.#begin();
      Turbo.visit(next.href, { frame: this.#frameId });
    } else {
      this.#frame?.removeAttribute("data-segmented-pending");
    }
  }

  #pressCurrent() {
    this.optionTargets.forEach((option) => option.classList.toggle("is-on", option.getAttribute("aria-current") === "page"));
    this.#layout();
  }

  // --- memory -----------------------------------------------------------------------
  //
  // A CLICK, not a state assignment: the choice has to travel the same path a real one does, or
  // the chart would come back on a mode its curve is not drawn in and the log on a tab its rows
  // are not filtered to. Everything downstream is already listening for that.
  //
  // A remembered value whose option is not here is no value at all — a bot's log loses the tab
  // its last order left, a range outlives the history it fitted — and the server's own default
  // stands untouched.
  #restore() {
    const stored = this.#stored;
    if (!stored) return;

    const option = this.optionTargets.find((target) => target.dataset.value === stored);
    if (option && !option.classList.contains("is-on")) option.click();
  }

  get #stored() {
    if (!this.element.dataset.segmentedKey) return null;

    try {
      return localStorage.getItem(`segmented:${this.element.dataset.segmentedKey}`);
    } catch {
      return null; // storage can be denied outright (private mode, embedded webview)
    }
  }

  #remember(value) {
    if (!this.element.dataset.segmentedKey) return;

    try {
      localStorage.setItem(`segmented:${this.element.dataset.segmentedKey}`, value);
    } catch {
      // Not being able to remember a choice is not a reason to fail making it.
    }
  }

  // A single-choice group is arrowed through, not tabbed through.
  keys(event) {
    const step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[event.key];
    if (!step) return;

    // Visible ones only: collapsed, the selected option is hidden from the menu because it is
    // the trigger, and arrowing onto something with no box focuses nothing.
    const options = this.optionTargets.filter((option) => option.offsetParent);
    const next = options[(options.indexOf(event.currentTarget) + step + options.length) % options.length];
    event.preventDefault();
    next.focus();
    next.click();
  }

  get #collapsed() {
    return this.element.classList.contains("segmented--collapsed");
  }

  #close() {
    this.element.classList.remove("is-open", "is-submenu");
    this.#action?.setAttribute("aria-expanded", "false");
    this.#listen(false);
    this.#size();
  }

  get #action() {
    return this.element.querySelector(".segmented__option--action[aria-expanded]");
  }

  // The collapsed box holds one pane at a time and the two are different heights, so it cannot
  // be sized by its content: `auto` does not animate, and the taller pane would leave the
  // shorter one sitting in a half-empty box. Measured in pixels, like the chip.
  #size() {
    if (!this.hasDropdownTarget) return;

    const sub = this.element.classList.contains("is-submenu");
    const menu = this.element.querySelector(".segmented__menu");
    const submenu = this.element.querySelector(".segmented__submenu");
    // The pane that is off screen is CLIPPED, not hidden, so without this its links stay in the
    // tab order behind the pane that is on screen — and a reader tabbing through them is
    // focusing things nobody can see. Expanded there is only ever one of the two on screen.
    submenu?.toggleAttribute("inert", !sub);
    menu.toggleAttribute("inert", this.#collapsed && sub);

    const pane = sub ? submenu : menu;
    const showing = this.#collapsed && (sub || this.element.classList.contains("is-open"));
    this.dropdownTarget.style.height = showing && pane ? `${pane.offsetHeight}px` : "";
  }

  #listen(on) {
    const method = on ? "addEventListener" : "removeEventListener";
    document[method]("click", this.dismiss);
    document[method]("keydown", this.dismiss);
  }

  #layout() {
    // Measured EXPANDED, always — the fold cannot be judged from inside it. Folding shrinks this
    // control and anything elastic beside it grows into the space it gave up, so a collapsed
    // control asking its parent for room is asking about a row its own fold rearranged: it would
    // never learn that it fits again. Unfolding for the measurement puts the row back the way the
    // answer has to be read, and an EXPANDED neighbour that stretched is squeezed back to what it
    // actually needs — which is the whole question. Class off and on inside one callback is a
    // single forced layout and no paint, so nothing is ever seen mid-flip.
    const was = this.#collapsed;
    this.element.classList.remove("segmented--collapsed");
    // Half a pixel of slack rather than rounding the control up to meet it: clientWidth is a whole
    // number, so a parent that shrink-wraps this control reports a hair less than it measures, and
    // a fraction of a pixel is not a reason to fold anything. Rounding the other operand instead
    // overshoots a room that is itself fractional, which is a fold with the row standing empty.
    const collapse = this.element.getBoundingClientRect().width / this.#scale() > this.#room() + 0.5;
    this.element.classList.toggle("segmented--collapsed", collapse);

    // Only on the way in or out: opening the menu resizes the options, which lands back here,
    // and a close on every pass would shut the menu on the very click that opened it.
    if (was !== collapse) this.#close();
    this.#moveThumb();
  }

  // The room this control actually has: its parent's width, less anything else standing in that
  // row and the gaps between. A control that measures the whole line while a switch shares it
  // believes it fits, stays expanded, and overflows — which is only ever visible at the width
  // where it was about to fold.
  #room() {
    const parent = this.element.parentElement;
    const gap = parseFloat(getComputedStyle(parent).columnGap) || 0;
    // Boxes only: a hidden field (the asset search's `kind`) takes no width and leaves no gap, and
    // charging a gap for it folded the switch with the room to spare.
    const scale = this.#scale();
    return [...parent.children].filter((child) => child.getClientRects().length > 0).reduce(
      (room, child) => (child === this.element ? room : room - child.getBoundingClientRect().width / scale - gap),
      parent.clientWidth
    );
  }

  // Box widths are read after transforms (getBoundingClientRect) and the parent's room before them (clientWidth). A sheet
  // zooming in is scaled past 1 for a moment, and a control measured then took itself for wider than its room and folded;
  // a transform resizes nothing, so no observer ever measured it again. Dividing by the parent's own scale puts every
  // width in layout pixels, whatever animation is running.
  #scale() {
    const parent = this.element.parentElement;
    return parent.offsetWidth ? parent.getBoundingClientRect().width / parent.offsetWidth : 1;
  }

  #moveThumb() {
    if (!this.hasThumbTarget) return;

    const none = this.cleared && !this.optionTargets.some((option) => option.classList.contains("is-on"));
    const selected = this.optionTargets.find((option) => option.classList.contains("is-on")) || this.optionTargets[0];
    if (!selected) return;
    this.thumbTarget.style.opacity = none && !this.#collapsed ? "0" : "";

    // Collapsed, the chip IS the trigger: it carries the selected label and sizes itself to it,
    // so the measured left and width have to go.
    if (this.#collapsed) {
      this.thumbTarget.textContent = none ? this.element.getAttribute("aria-label") : selected.textContent.trim();
      this.thumbTarget.style.left = this.thumbTarget.style.width = "";
      return;
    }
    this.thumbTarget.textContent = "";

    // Rects, not offsetLeft/offsetWidth: those round to whole pixels, and a label half a pixel
    // wider than its slot pushes the chip that half pixel into the track's padding — visible as
    // a thinner gap on whichever side the chip sits.
    const track = this.element.getBoundingClientRect();
    const rect = selected.getBoundingClientRect();
    // No box at all: the control is inside something still closed — a menu, a hidden pane — and
    // every rect reads zero. Placing the chip on that spends the un-animated FIRST placement on a
    // measurement of nothing, so the real one slides in from the left edge the moment the box
    // opens. Nothing is on screen to place, so there is nothing to do until there is.
    if (!rect.width) return;
    // Rects are read after transforms and the chip is placed before them: measured inside a menu still
    // zooming in (the settings menu's 0.96 → 1), unscaled it would land short and stay there.
    const scale = this.#scale();
    const left = (rect.left - track.left) / scale;
    const width = rect.width / scale;

    // First placement must not slide in from the left edge — unless the page before left a chip
    // here mid-slide, which it starts from instead, so the slide carries on across the swap.
    if (!this.placed) {
      const from = handoffs.get(identity(this.element));
      this.thumbTarget.style.transition = "none";
      if (from) {
        this.thumbTarget.style.left = `${from.left}px`;
        this.thumbTarget.style.width = `${from.width}px`;
        this.thumbTarget.offsetHeight; // flush, so the move below animates
        this.thumbTarget.style.transition = "";
      }
    }
    this.thumbTarget.style.left = `${left}px`;
    this.thumbTarget.style.width = `${width}px`;
    if (!this.placed) {
      this.thumbTarget.offsetHeight; // flush, so the next move animates
      this.thumbTarget.style.transition = "";
      this.placed = true;
    }
  }
}
