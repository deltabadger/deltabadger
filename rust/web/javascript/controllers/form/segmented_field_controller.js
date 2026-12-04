import { Controller } from "@hotwired/stimulus"

// Carries a segmented control's choice into the form it sits in.
//
// `segmented` owns the chip and announces the choice as `segmented:change`; it renders BUTTONS,
// which post nothing. This is the whole of the join between the two — the hidden field the form
// actually submits.
//
// <div data-controller="form--segmented-field"
//      data-action="segmented:change->form--segmented-field#set">
//   <%= render 'shared/segmented', options: ... %>
//   <input type="hidden" name="format" data-form--segmented-field-target="field">
// </div>
//
// A choice the server refuses (a 422: the display currency needs market data) is put back: the chip returns to
// the last value the server accepted. Only the LATEST pick is put back — each pick is numbered, a submission
// carries the number of the pick it sent, and a late refusal of an older pick (a newer one already chosen,
// perhaps of the same value) changes nothing.
export default class extends Controller {
  static targets = ["field"]

  connect() {
    this.accepted = this.fieldTarget.value
    this.pick = 0
    this.element.addEventListener("turbo:submit-start", this.#started)
    this.element.addEventListener("turbo:submit-end", this.#ended)
  }

  disconnect() {
    this.element.removeEventListener("turbo:submit-start", this.#started)
    this.element.removeEventListener("turbo:submit-end", this.#ended)
  }

  set(event) {
    this.pick += 1
    this.fieldTarget.value = event.detail.value
  }

  #started = (event) => { event.detail.formSubmission.pick = this.pick }

  #ended = (event) => {
    const { formSubmission, success } = event.detail
    const sent = formSubmission.body?.get?.(this.fieldTarget.name)
    if (success) { if (sent != null) this.accepted = sent; return }
    if (formSubmission.pick !== this.pick) return
    this.fieldTarget.value = this.accepted
    const segmented = this.element.querySelector("[data-controller~='segmented']")
    this.application.getControllerForElementAndIdentifier(segmented, "segmented")?.choose(this.accepted)
  }
}
