import { Controller } from "@hotwired/stimulus"

// The Index view while its market-data provider syncs (D-INDEX-SYNC-FIRST): the view again every 10 s, in its frame,
// until the list replaces this block. Leaving the view stops it; coming back starts it again.
export default class extends Controller {
  static values = { url: String, frame: String }

  connect() {
    this.timer = setTimeout(() => Turbo.visit(this.urlValue, { frame: this.frameValue }), 10000)
  }

  disconnect() {
    clearTimeout(this.timer)
  }
}
