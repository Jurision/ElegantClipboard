import { expect, test } from "@playwright/test";

test("preview drag selects plain text, preserves the selection on retry and scrolls", async ({ page }) => {
  await page.addInitScript(() => {
    const handlers = new Map<string, (event: {payload: unknown}) => void>();
    const hover: boolean[] = [];
    Object.assign(window, {
      __TAURI__: { event: {
        listen(name: string, handler: (event: {payload: unknown}) => void) {
          handlers.set(name, handler);
        },
        async emitTo(label: string, name: string, payload: { active: boolean }) {
          if (label === "main" && name === "text-preview-hover") hover.push(payload.active);
        },
      } },
      hover,
      send: (token: number, text: string, query?:string) => handlers.get("text-preview-update")?.({payload: {token, text,query}}),
    });
  });
  await page.goto("/text-preview.html");
  const source = "start 选中这一段 end\n" + "other line\n".repeat(100);
  await page.evaluate((s) => Reflect.get(window, "send")(1, s), source);
  const content = page.locator("#content");
  await expect(content).toContainText("选中这一段");
  const points = await content.evaluate((el) => {
    const range = document.createRange();
    range.setStart(el.firstChild!, 6);
    range.setEnd(el.firstChild!, 11);
    const rect = range.getBoundingClientRect();
    return [rect.left + 1, rect.right - 1, rect.top + rect.height / 2];
  });
  await page.mouse.move(points[0], points[2]);
  await page.mouse.down();
  await page.mouse.move(points[1], points[2], {steps: 10});
  await page.mouse.up();
  await expect.poll(() => page.evaluate(() => window.getSelection()?.toString())).toBe("选中这一段");
  await page.evaluate((s) => Reflect.get(window, "send")(1, s), source);
  // Exercise the actual copy handler with an in-memory clipboard only.
  const result = await page.evaluate(() => {
    const data = new DataTransfer();
    const copy = new ClipboardEvent("copy", {clipboardData: data, cancelable: true});
    document.dispatchEvent(copy);
    return [copy.defaultPrevented, data.getData("text/plain"), data.types, Reflect.get(window, "hover").includes(true)];
  });
  expect(result).toEqual([true, "选中这一段", ["text/plain"], true]);
  await page.mouse.wheel(0, 280);
  await expect.poll(() => content.evaluate(el => el.scrollTop)).toBeGreaterThan(0);
  await page.evaluate(() => Reflect.get(window, "send")(2, "另一条"));
  await expect(content).toHaveText("另一条");
  expect(await page.evaluate(() => window.getSelection()?.toString())).toBe("");
  expect(await content.evaluate(el => el.scrollTop)).toBe(0);
  await page.evaluate(()=>Reflect.get(window,"send")(3,"包装"+"\nline".repeat(300)+" SHIPPING","shipping 包装"));
  await expect(page.locator("#position")).toHaveText("1 / 2");
  await page.locator("#next").click();
  await expect(page.locator("#position")).toHaveText("2 / 2");
  await expect.poll(()=>content.evaluate(el=>el.scrollTop)).toBeGreaterThan(0);
  await page.locator("#prev").click();
  await expect(page.locator("#position")).toHaveText("1 / 2");
  await page.evaluate(()=>Reflect.get(window,"send")(4,"empty","missing"));
  await expect(page.locator("#matches")).toBeHidden();
});

test("edit the full text inside a resizing history card, save on blur and undo", async ({ page }) => {
  const original = "第一条测试文字" + "长文".repeat(130);
  await page.addInitScript((source) => {
    const writes: unknown[] = [];
    let text = source;
    Object.assign(window, {writes, __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} }, __TAURI_INTERNALS__: {
      metadata: {currentWindow: {label: "main"}, currentWebview: {label: "main"}},
      transformCallback: () => 1,
      unregisterCallback: () => {},
      async invoke(cmd: string, args: {key?: string; newText?: string}) {
        const item = {
          id:7, source_app_name:"Sample", content_type:"text", text_content:text, preview:text.slice(0,200), content_hash:"hash"+writes.length,
          is_pinned:false, is_favorite:false, byte_size:text.length, created_at:"2026-01-20T05:02:01Z",
          file_paths:null, image_path:null,
        };
        if (cmd === "get_settings_batch") return {};
        if (cmd === "get_setting" && args?.key === "ui_settings_json") return JSON.stringify({onboardingCompleted:true});
        if (cmd === "get_clipboard_items") return [{...item, text_content:null}];
        if (cmd === "get_clipboard_item") return item;
        if (cmd === "edit_history_text") {
          writes.push(args);
          text = args.newText ?? source;
          return "hash"+writes.length;
        }
        if (cmd === "open_text_editor_window") writes.push("unexpected window");
        if (cmd.includes("groups") || cmd.includes("plugins")) return [];
        return null;
      },
    }});
  }, original);
  await page.goto("/");
  const row = page.getByText("第一条测试文字", {exact:false}).first();
  await expect(row).toBeVisible();
  await page.getByLabel("按复制日期筛选").selectOption("week");
  await page.locator("[data-filter-source]").first().click();
  await page.getByRole("button",{name:"Sample ×"}).click();
  await page.getByRole("button",{name:"最近 7 天 ×"}).click();
  await row.hover();
  await page.getByRole("button", { name: "编辑", exact:true }).click();
  const field = page.locator("[data-inline-edit] textarea");
  await expect(field).toBeFocused();
  await expect(field).toHaveValue(original);
  await expect(page.getByRole("button", { name: /保存/ })).toHaveCount(0);
  const narrow = (await field.boundingBox())!;
  expect(narrow.width).toBeGreaterThan(280);
  await page.setViewportSize({width:540, height:640});
  await expect.poll(async () => (await field.boundingBox())!.width).toBeGreaterThan(narrow.width + 100);
  await field.fill("新内容");
  await expect.poll(async () => (await field.boundingBox())!.height).toBeLessThan(narrow.height);
  await field.press("End");
  await field.press("Enter");
  await field.pressSequentially("line2");
  const writes = () => page.evaluate(() => Reflect.get(window, "writes"));
  await expect.poll(writes).toEqual([expect.objectContaining({id:7, newText:"新内容\nline2"})]);
  await field.fill("长".repeat(2500));
  expect(await field.evaluate(el => el.scrollHeight > el.clientHeight && el.scrollWidth <= el.clientWidth)).toBe(true);
  await page.locator("input").first().click();
  await expect(field).toHaveCount(0);
  await page.getByRole("button", {name:"撤销"}).click();
  await expect.poll(writes).toHaveLength(3);
  expect((await writes())[2]).toMatchObject({id:7, newText:null});
  await expect(row).toBeVisible();
  await row.click({button:"right"});
  await page.getByRole("menuitem", {name:"编辑",exact:true}).click();
  await expect(field).toBeFocused();
  await field.fill("取消草稿");
  await field.press("Escape");
  await expect(field).toHaveCount(0);
  expect(await writes()).toHaveLength(3);
});

test("preview shadow follows corners without a rectangular background on theme changes", async ({ page }) => {
  await page.setViewportSize({ width: 310, height: 112 });
  await page.addInitScript(() => {
    const handlers = new Map<string, (event: { payload: unknown }) => void>();
    Object.assign(window, {
      __TAURI__: { event: {
        listen(name: string, callback: (event: { payload: unknown }) => void) { handlers.set(name, callback); },
        async emitTo() {},
      } },
      deliver: (name: string, payload: unknown) => handlers.get(name)!({ payload }),
    });
  });
  await page.goto("/text-preview.html");
  await page.evaluate(() => Reflect.get(window, "deliver")("text-preview-update", {
    token: 10, text: "悬浮预览", windowEffect: "mica", theme: "light",
  }));
  const panel = page.locator("#panel");
  await expect(panel).toHaveCSS("opacity", "1");
  for (const [theme, windowEffect, sharpCorners] of [
    ["light", "mica", false], ["dark", "acrylic", false], ["dark", "none", true], ["light", "tabbed", false],
  ] as const) {
    await page.evaluate((payload) => Reflect.get(window, "deliver")("text-preview-theme", payload),
      { theme, windowEffect, sharpCorners });
    await expect(panel).toHaveCSS("border-top-left-radius", sharpCorners ? "0px" : "8px");
    await expect(page.locator("html")).not.toHaveAttribute("data-window-effect");
    const png = await page.screenshot({
      omitBackground: true, animations: "disabled", scale: "css",
      path: test.info().outputPath(theme + "-" + windowEffect + ".png"),
    });
    await test.info().attach(theme + "-" + windowEffect, { body: png, contentType: "image/png" });
    const pixels = await page.evaluate(async (base64) => {
      const img = new Image();
      img.src = "data:image/png;base64," + base64;
      await img.decode();
      const canvas = document.createElement("canvas");
      canvas.width = img.width;
      canvas.height = img.height;
      const ctx = canvas.getContext("2d")!;
      ctx.drawImage(img, 0, 0);
      const at = (x: number, y: number) => ctx.getImageData(x, y, 1, 1).data;
      return {
        corners: [[0,0], [309,0], [0,111], [309,111]].map(([x, y]) => at(x, y)[3]),
        outside: at(155, 111)[3], shadow: at(155, 104)[3],
        curve: at(8, 8)[3], fill: [...at(155, 60)],
      };
    }, png.toString("base64"));
    expect(pixels.corners).toEqual([0, 0, 0, 0]);
    expect(pixels.outside).toBeLessThanOrEqual(3);
    expect(pixels.shadow).toBeGreaterThan(pixels.outside);
    expect(pixels.shadow).toBeLessThan(90);
    expect(pixels.curve > 128).toBe(sharpCorners);
    expect(pixels.fill[3]).toBe(255);
    expect(pixels.fill[0] < 128).toBe(theme === "dark");
  }
});
