import { Controller } from "@hotwired/stimulus"

// The Index view while its market-data provider syncs (D-INDEX-SYNC-FIRST): the view again every 10 s, in its frame,
// until the list replaces this block; at once after Sync now, and when the "syncing" toast is removed (the run ended), so
// the view and the toast change together. Leaving the view stops it; coming back starts it again.
export default class extends Controller {
  static values = { url: String, frame: String }

  connect() {
    this.timer = setTimeout(() => this.refresh(), 10000)
    this.ended = (event) => {
      const stream = event.target
      // Not over a navigation already under way in the frame (the Asset view asked for).
      const busy = document.getElementById(this.frameValue)?.hasAttribute("busy")
      if (stream.getAttribute("action") === "remove" && stream.getAttribute("target") === "flash-syncing" && !busy) this.refresh()
    }
    document.addEventListener("turbo:before-stream-render", this.ended)
  }

  disconnect() {
    clearTimeout(this.timer)
    document.removeEventListener("turbo:before-stream-render", this.ended)
  }

  // Sync now answered: the button stays off until the view, now syncing, replaces it. A failed post leaves it usable.
  synced(event) {
    if (!event.detail.success) return
    event.detail.formSubmission?.submitter?.setAttribute("disabled", "disabled")
    this.refresh()
  }

  // The 10 s poll stays set: it retries if this visit fails, and goes with this block when the visit replaces it.
  refresh() {
    Turbo.visit(this.urlValue, { frame: this.frameValue })
  }
}
