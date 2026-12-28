import { api } from "./api.ts";

export type PluginUpdate = {
  id: string;
  kind: "source" | "service";
  expected_version: string;
  version: string;
  url: string;
  size: number;
  sha256: string;
};

// 预检令牌有数量和时间限制，逐包预检并立即提交。
export async function installUpdates(
  updates: PluginUpdate[],
  signal: AbortSignal,
  onProgress: (id: string, position: number) => void,
) {
  const failures = new Map<string, string>();
  for (const [index, update] of updates.entries()) {
    signal.throwIfAborted();
    onProgress(update.id, index + 1);
    try {
      const plan = await api("/plugins/preview", "POST", update, false, signal);
      signal.throwIfAborted();
      if (
        plan.id !== update.id ||
        plan.kind !== update.kind ||
        plan.installed_version !== update.expected_version ||
        plan.version !== update.version
      ) {
        throw new Error("插件版本已变化，请重新检查更新");
      }
      await api(
        "/plugins/install",
        "POST",
        { token: plan.token },
        false,
        signal,
      );
    } catch (cause) {
      const error = cause as Error & { status?: number };
      if (signal.aborted || [401, 403, 429].includes(error.status ?? 0)) {
        throw error;
      }
      failures.set(update.id, error.message);
    }
  }
  return failures;
}
