import { Controller } from "@hotwired/stimulus"
import { fetch as turboFetch, morphElements, renderStreamMessage, cache } from "@hotwired/turbo"

// The display-currency picker (both menus: the desktop dropdown and the mobile menu).
//
// On a pick every display-currency amount on the page ([data-money]) pulses at once, keeping its value. The pick is
// saved (204, no redirect: the page is never visited), then the page is asked again and only its currency regions
// are morphed into it. Each amount stops pulsing as its new value lands. A part the server cannot give yet (it comes
// as a loader) is not morphed: its old value keeps pulsing until a broadcast or refresh brings the new one. Nothing is
// ever emptied or replaced by a spinner.
//
// One save at a time, for every picker on the page: a pick made while one is in flight waits (only the newest), as
// a write cannot be undone by aborting it. A refused pick (422) puts the chips back and shows the server's toast; a lost
// answer is asked again, the save being the same whichever time it lands.

const REGIONS = "[id^='global-pnl'], [id^='pnl_bots_'], #tracker_scope"
const LOADER = ".loader, .loader--small, [class*='__loading']"
const PULSE = "is-converting"
const TRIES = 5

let accepted = null // the currency the server last saved
let drawn = null    // the currency the page's amounts are drawn in
let wanted = null   // the newest pick not yet saved
let running = false
let generation = 0  // bumped by every pick: a region answer for an older pick is not applied
let morphing = false
let guardUntil = 0  // until when a stream drawn in another currency is taken for one published before the switch
const GUARD = 30_000

export default class extends Controller {
  static targets = ["field"]

  // A picker drawn by the server (a visit, or a refresh another tab's switch broadcast) says what is saved and drawn.
  connect() {
    if (!running) accepted = drawn = this.fieldTarget.value
  }

  pick(event) {
    wanted = event.detail.value
    generation += 1
    pulse()
    // Not cached for Back while amounts pulse: Turbo decides that before `turbo:before-cache`.
    cache.exemptPageFromCache()
    if (!running) run(this.element, this.application)
  }
}

const pulse = () => { for (const node of document.querySelectorAll("[data-money]")) node.classList.add(PULSE) }
const settle = (root = document) => { for (const node of root.querySelectorAll(`.${PULSE}`)) if (!node.closest("[data-currency-held]")) node.classList.remove(PULSE) }

async function run(form, application) {
  running = true
  try {
    // Until no pick waits and the page is drawn in what is saved: a pick that comes during the redraw is saved after it,
    // and a redraw a later pick overtook is made again even if that pick is refused.
    while (wanted !== null || drawn !== accepted) {
      while (wanted !== null) {
        const pick = wanted
        wanted = null
        const answer = await save(form, pick)
        if (answer.saved) {
          accepted = pick
          guardUntil = Date.now() + GUARD
          cache.clear()
          chips(application, accepted)
        } else if (answer.refused) {
          renderStreamMessage(answer.body)
          if (wanted === null) { chips(application, accepted); if (drawn === accepted) settle() }
        }
      }
      if (drawn !== accepted && !(await redraw(generation, accepted))) break
    }
  } finally {
    running = false
    if (!document.querySelector(`.${PULSE}`)) cache.resetCacheControl()
  }
}

async function save(form, pick) {
  // Urlencoded, as Turbo sends a form: the server reads `_method` (a PATCH) from that body only.
  const body = new URLSearchParams(new FormData(form))
  body.set("user[display_currency]", pick)
  for (let attempt = 0; attempt < TRIES; attempt++) {
    try {
      const response = await turboFetch(form.action, { method: "POST", body, headers: { Accept: "text/vnd.turbo-stream.html" } })
      if (response.status === 204) return { saved: true }
      if (response.status === 422) return { refused: true, body: await response.text() }
    } catch { /* lost: asked again below */ }
    await new Promise((resolve) => setTimeout(resolve, 250 * 2 ** attempt))
  }
  // Never answered: the page is visited anew, so chips and figures are the server's.
  location.reload()
  return {}
}

// Every picker on the page shows `code`, and posts it.
function chips(application, code) {
  for (const form of document.querySelectorAll("[data-controller~='currency-switch']")) {
    const field = form.querySelector("input[name='user[display_currency]']")
    if (field) field.value = code
    const segmented = form.querySelector("[data-controller~='segmented']")
    if (segmented) application.getControllerForElementAndIdentifier(segmented, "segmented")?.choose(code)
  }
}

// True once the page is drawn in `currency`, or nothing more can be done here (another pick, another page, a reload).
async function redraw(asked, currency) {
  const url = location.href
  let html
  for (let attempt = 0; attempt < TRIES && html === undefined; attempt++) {
    try {
      const response = await turboFetch(url, { headers: { Accept: "text/html" } })
      if (response.ok) html = await response.text()
    } catch { /* asked again */ }
    if (html === undefined) await new Promise((resolve) => setTimeout(resolve, 250 * 2 ** attempt))
  }
  // Another pick or another page since: what was asked for is not what is on screen.
  if (asked !== generation) return true
  if (url !== location.href) {
    // The same page under another scope (its frame advanced the URL): asked for again, as what the frame brought may be
    // drawn in the old currency.
    if (new URL(url).pathname === location.pathname) return redraw(asked, currency)
    drawn = currency
    return true
  }
  if (html === undefined) { location.reload(); return false }
  const next = new DOMParser().parseFromString(html, "text/html")
  for (const region of document.querySelectorAll(REGIONS)) {
    const incoming = next.getElementById(region.id)
    if (!incoming) {
      // The headline of the filter chosen before: its replacement came drawn in the old currency and was not applied.
      const section = region.closest(".dash-intro"), other = next.querySelector(".dash-intro")
      if (section && other) section.replaceWith(document.adoptNode(other))
      continue
    }
    morphing = true
    try { morphElements(region, incoming, { callbacks: { beforeNodeMorphed: hold } }) } finally { morphing = false }
    keepFilters(region)
    // The headline's hover keeps the figure it returns to: read again from the new amounts.
    const sparks = [region, ...region.querySelectorAll("[data-controller~='pnl-spark']")].filter((element) => element.matches("[data-controller~='pnl-spark']"))
    for (const element of sparks) window.Stimulus?.getControllerForElementAndIdentifier(element, "pnl-spark")?.connect()
  }
  drawn = currency
  settle()
  return true
}

// A node the server sends as a loader (its own child is one) keeps what it shows, pulsing, until a broadcast or a
// refresh replaces it.
function hold(node, next) {
  if (!(node instanceof Element) || !(next instanceof Element)) return true
  const loading = [...next.children].some((child) => child.matches(LOADER))
  if (!loading || [...node.children].some((child) => child.matches(LOADER))) return true
  node.setAttribute("data-currency-held", "")
  return false
}

// The order filter: its chip as the reader left it, and the rows it hides hidden again (the morph took the server's
// attributes and styles).
function keepFilters(region) {
  for (const element of region.querySelectorAll("[data-controller~='order-filter']")) {
    const filter = window.Stimulus?.getControllerForElementAndIdentifier(element, "order-filter")
    filter?.updateVisibility?.()
    filter?.updateHeader?.()
  }
}

// What the reader chose and the controllers set stays as it is: the open pane and filter chip (classes, ARIA, hidden,
// styles, the filter's value), a measured headline. A switch changes amounts, never any of these.
const KEPT = /^(class|style|hidden|aria-.*|data-order-filter-current-value)$/
addEventListener("turbo:before-morph-attribute", (event) => {
  if (morphing && KEPT.test(event.detail.attributeName)) event.preventDefault()
})

// A broadcast or refresh that replaces a held node ends its hold; one that arrives drawn in a currency no longer
// chosen (published before the switch) is not applied, and the regions are asked for again.
addEventListener("turbo:before-stream-render", (event) => {
  const render = event.detail.render
  event.detail.render = async (stream) => {
    const unit = Date.now() < guardUntil && accepted && document.querySelector(`[data-controller~='currency-switch'] [data-value='${accepted}']`)?.textContent.trim()
    const amounts = unit ? stream.templateElement?.content?.querySelectorAll("[data-money] small") ?? [] : []
    if ([...amounts].some((small) => small.textContent.trim() !== unit)) {
      if (!running) { drawn = null; run(null, window.Stimulus) }
      return
    }
    await render(stream)
  }
})

// A page left while amounts still pulse is not kept for Back: it would come back looking settled in the old currency.
addEventListener("turbo:before-cache", () => {
  if (document.querySelector(`.${PULSE}`)) cache.exemptPageFromCache()
})
