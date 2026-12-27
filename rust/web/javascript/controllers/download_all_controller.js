import { Controller } from "@hotwired/stimulus";

// One button for several downloads: each `file` target is a hidden download link.
// Apart in time, because Safari keeps only the last of several downloads started at once.

// Connects to data-controller="download-all"
export default class extends Controller {
  static targets = ["file"];

  download() {
    this.fileTargets.forEach((link, i) => setTimeout(() => link.click(), i * 500));
  }
}
