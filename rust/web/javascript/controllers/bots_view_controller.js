import { Controller } from "@hotwired/stimulus"

// The dashboard's dot menu "Grid mode" switch (3.0): the bots as tiles, or as the table (the default). Kept in the
// `bots_view` cookie, which the server reads to draw the page in it at once; a flip re-lays the list in place.
export default class extends Controller {
  toggle() {
    const grid = this.element.checked
    document.cookie = grid ? "bots_view=grid; path=/; max-age=31536000; samesite=lax" : "bots_view=; path=/; max-age=0; samesite=lax"
    document.querySelector(".itiles")?.classList.toggle("itiles--table", !grid)
  }
}
