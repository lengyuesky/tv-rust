import assert from "node:assert/strict";
import { test } from "node:test";
import { installUpdates, type PluginUpdate } from "../src/plugin-updates.ts";

function target(id: string): PluginUpdate {
  return {
    id,
    kind: "source",
    expected_version: "1.0.0",
    version: "1.1.0",
    url: "https://example.org/" + id,
    size: 42,
    sha256: "a".repeat(64),
  };
}

test("逐包预检并立即安装，跳过过期版本，单个包失败后继续更新", async (t) => {
  const calls: string[] = [];
  t.mock.method(
    globalThis,
    "fetch",
    async (url: string, request: RequestInit) => {
      const body = JSON.parse(String(request.body));
      if (url === "/api/plugins/install") {
        calls.push("install " + body.token);
        return Response.json({ ok: true });
      }
      calls.push("preview " + body.id);
      if (body.id === "broken") {
        return Response.json({ error: "校验失败" }, { status: 400 });
      }
      return Response.json({
        ...body,
        token: body.id,
        installed_version:
          body.id === "stale" ? "2.0.0" : body.expected_version,
      });
    },
  );
  const updates = ["first", "broken", "stale", "last"].map(target);
  const failures = await installUpdates(
    updates,
    new AbortController().signal,
    () => {},
  );
  assert.deepEqual(calls, [
    "preview first",
    "install first",
    "preview broken",
    "preview stale",
    "preview last",
    "install last",
  ]);
  assert.equal(failures.get("broken"), "校验失败");
  assert.match(failures.get("stale")!, /版本已变化/);
  assert.equal(failures.size, 2);
});

test("管理员权限失效后停止整批更新", async (t) => {
  const fetch = t.mock.method(globalThis, "fetch", async () =>
    Response.json({ error: "需要管理员权限" }, { status: 403 }),
  );
  await assert.rejects(
    installUpdates(
      [target("one"), target("two")],
      new AbortController().signal,
      () => {},
    ),
    /需要管理员权限/,
  );
  assert.equal(fetch.mock.callCount(), 1);
});
