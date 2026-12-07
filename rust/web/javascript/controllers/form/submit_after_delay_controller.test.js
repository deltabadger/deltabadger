// bun test rust/web/javascript/controllers/form — the delayed save holds only for the field being typed in.
import { expect, test } from "bun:test";
import Controller from "./submit_after_delay_controller.js";

const form = (fields) => {
  let sent = 0;
  const element = { querySelectorAll: () => fields, requestSubmit: () => { sent += 1; } };
  return { controller: new Controller({ scope: { element } }), sent: () => sent };
};
const number = (value) => ({ type: "number", value, defaultValue: "100" });
const settle = () => new Promise((resolve) => setTimeout(resolve, 300));

test("a typed amount saves beside a basket weight drawn as 20.0", async () => {
  const amount = number("500");
  const { controller, sent } = form([amount, number("20.0"), number("60.0")]);
  controller.initialize();
  controller.submit({ target: amount, data: "0" });
  await settle();
  expect(sent()).toBe(1);
});

test("a half-typed amount waits", async () => {
  const amount = number("1.50");
  const { controller, sent } = form([amount]);
  controller.initialize();
  controller.submit({ target: amount, data: "0" });
  await settle();
  expect(sent()).toBe(0);
});
