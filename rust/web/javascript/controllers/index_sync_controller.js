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
      if (stream.getAttribute("action") === "remove" && stream.getAttribute("target") === "flash-syncing") this.refresh()
    }
    document.addEventListener("turbo:before-stream-render", this.ended)
  }

  disconnect() {
    clearTimeout(this.timer)
    document.removeEventListener("turbo:before-stream-render", this.ended)
  }

  // Sync now answered: the button stays off until the view, now syncing, replaces it.
  synced(event) {
    event.detail.formSubmission?.submitter?.setAttribute("disabled", "disabled")
    this.refresh()
  }

  refresh() {
    clearTimeout(this.timer)
    Turbo.visit(this.urlValue, { frame: this.frameValue })
  }
}
