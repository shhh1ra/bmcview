import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import vm from "node:vm";

// Исполняем функции настоящего UI с минимальным canvas, без окна и BMC.
const source = readFileSync(new URL("../ui/src/main.ts", import.meta.url), "utf8");
function load(name, context) {
  const match = source.match(new RegExp(`function ${name}\\([\\s\\S]*?\\n}\\r?\\n`));
  assert.ok(match, `function ${name} exists`);
  vm.createContext(context);
  vm.runInContext(stripTypeScriptTypes(match[0]), context);
  return context[name];
}

for (const count of [1, 192]) {
  for (const fallback of [false, true]) {
    test(`render ${count} blocks via ${fallback ? "postMessage array" : "binary IPC"}`, () => {
      const bytes = new Uint8Array(6 + count * (4 + 64 * 64 * 4));
      const header = new DataView(bytes.buffer);
      header.setUint16(0, 1024, true);
      header.setUint16(2, 768, true);
      header.setUint16(4, count, true);
      let drawn = 0;
      let status;
      const context = {
        ArrayBuffer, Uint8Array, Uint8ClampedArray, DataView,
        BLOCK: 64, BLOCK_BYTES: 16384,
        canvas: { width: 0, height: 0 }, stageMessage: { hidden: false },
        applyScale() {}, setStatus(value) { status = value; },
        ImageData: class { constructor(pixels, width, height) {
          assert.equal(pixels.length, 16384);
          assert.equal(width, 64); assert.equal(height, 64);
        } },
        ctx: { putImageData() { drawn++; } },
      };
      load("drawFrame", context)(fallback ? [...bytes] : bytes.buffer);
      assert.equal(drawn, count);
      assert.equal(context.stageMessage.hidden, true);
      assert.equal(status, "на связи");
    });
  }
}

test("renderer diagnostic contains only types and sizes", () => {
  let reported;
  const context = {
    ArrayBuffer, Uint8Array, DataView, TypeError, RangeError,
    invoke(command, args) { assert.equal(command, "report_video"); reported = args.report; return Promise.resolve(); },
    console,
  };
  const report = load("reportRenderer", context);
  report("error", [64, 0, 32, 0, 1, 0, 123, 45], new TypeError("secret password or screen data"));
  assert.deepEqual(JSON.parse(JSON.stringify(reported)), {
    stage: "error", payloadKind: "array", bytes: 8, width: 64, height: 32, blocks: 1, error: "typeError",
  });
  assert.ok(!JSON.stringify(reported).includes("secret"));
});

test("diagnostics distinguish absent, incomplete, invalid and delivered video", () => {
  const context = { statusLabel: { title: "" }, stageMessage: { hidden: false, textContent: "" } };
  const handle = load("onEvent", context);
  const base = { type: "videoStatus", messages: 0, unchanged: 0, assembled: 0, decoded: 0, error: null };
  for (const [fields, expected] of [
    [{}, /BMC ещё не прислал/],
    [{ messages: 10, unchanged: 10 }, /ожидается полный кадр/],
    [{ messages: 10, assembled: 2, error: "JPEG error" }, /Ошибка обработки видео: JPEG/],
    [{ messages: 10, assembled: 2, decoded: 2 }, /декодированы, но ещё не отображены/],
  ]) {
    handle({ ...base, ...fields });
    assert.match(context.stageMessage.textContent, expected);
  }
  context.stageMessage.textContent = "Ошибка отображения видео: test";
  handle(base);
  assert.equal(context.stageMessage.textContent, "Ошибка отображения видео: test");
});
