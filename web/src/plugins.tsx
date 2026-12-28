import { useEffect, useRef, useState } from "react";
import {
  Download,
  Loader2,
  MonitorPlay,
  Plus,
  Radio,
  RefreshCw,
  Trash2,
} from "lucide-react";
import { api } from "./api";
import { Busy, Confirm, Modal, Notice, clearToasts, toast } from "./ui";
import { InstallDialog } from "./plugin-install";
import { installUpdates, type PluginUpdate } from "./plugin-updates";
import "./plugins.css";

type Field = {
  key: string;
  type: "boolean" | "number" | "string" | "secret";
  label: string;
  required: boolean;
  default: string | number | boolean | null;
};

type Plugin = {
  id: string;
  name: string;
  kind: "source" | "service";
  version: string;
  origin: "bundled" | "local";
  status: "ready" | "starting" | "stopped" | "faulted";
  enabled: boolean;
  message: string;
  mounts: string[];
  instances: number;
  subscription_hint: string | null;
  fields: Field[];
  settings: Record<string, string | number | boolean | null>;
  rollback: boolean;
};

export type SubscriptionImporter = { id: string; name: string; hint: string };
export type ClientService = {
  id: string;
  name: string;
  mounts: string[];
  connection_hint: string | null;
};

type Overview = { plugins: Plugin[]; index_url: string };
type UpdateCheck = { updates: PluginUpdate[]; error?: string };
const statusLabel = {
  ready: "运行中",
  starting: "启动中",
  stopped: "已停用",
  faulted: "故障",
};
const originLabel = {
  bundled: "外部目录",
  local: "本地安装",
};
const actions = {
  enable: "启用",
  disable: "停用",
  restart: "重启",
  settings: "保存设置",
  rollback: "回滚",
  uninstall: "卸载",
};
type Action = keyof typeof actions;
type Dialog =
  | { action: "install" }
  | {
      action: "disable" | "rollback" | "uninstall" | "settings";
      plugin: Plugin;
    };

function PluginFields({ plugin }: { plugin: Plugin }) {
  return plugin.fields.map((field) => {
    const { key, label, type, required } = field;
    const value = plugin.settings[key] ?? field.default;
    if (type === "boolean") {
      return (
        <label key={key} className="plugin-checkbox">
          <input type="checkbox" name={key} defaultChecked={value === true} />
          {label}
        </label>
      );
    }
    const secret = type === "secret";
    const saved = secret && plugin.settings[key] === true;
    return (
      <label key={key}>
        {label}
        <input
          name={key}
          type={secret ? "password" : type === "number" ? "number" : "text"}
          required={required && !saved}
          defaultValue={secret ? "" : String(value ?? "")}
          step={type === "number" ? "any" : undefined}
          autoComplete={secret ? "new-password" : "off"}
          placeholder={saved ? "已设置，留空保留原值" : undefined}
        />
      </label>
    );
  });
}

function readSettings(fields: Field[], data: FormData) {
  const settings: Record<string, string | number | boolean | null> = {};
  for (const { key, type } of fields) {
    const value = String(data.get(key) ?? "");
    if (type === "secret" && !value) continue;
    if (type === "boolean") settings[key] = data.has(key);
    else if (type === "number")
      settings[key] = value === "" ? null : Number(value);
    else settings[key] = value;
  }
  return settings;
}

function impact(plugin: Plugin, action: "rollback" | "disable" | "uninstall") {
  if (action === "rollback") return "将恢复上一版本并沿用当前设置。";
  if (action === "uninstall")
    return "将移除本地安装包，保留配置、订阅和观看记录。缺少相同 ID 的插件时，相关功能会停用。";
  if (plugin.kind === "service") return "客户端将无法通过这个插件连接服务器。";
  return "依赖此插件的 " + plugin.instances + " 个视频源将无法搜索与播放。";
}

export function PluginsPage({
  onImport,
  importing,
}: {
  onImport: (plugin: SubscriptionImporter) => void;
  importing: boolean;
}) {
  const [overview, setOverview] = useState<Overview>();
  const [loadError, setLoadError] = useState("");
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [reload, setReload] = useState(0);
  const [check, setCheck] = useState<UpdateCheck>();
  const [progress, setProgress] = useState("");
  const batch = useRef<AbortController | null>(null);
  const verified = useRef<Overview | null>(null);

  const local = overview?.plugins.filter((p) => p.origin === "local") ?? [];
  const versions = local
    .map((p) => [p.id, p.kind, p.version].join(":"))
    .join(",");
  const installed = new Map(local.map((p) => [p.id, p]));
  const updates = new Map<string, PluginUpdate>();
  for (const target of check?.updates ?? []) {
    const plugin = installed.get(target.id);
    if (
      plugin?.kind === target.kind &&
      plugin.version === target.expected_version
    )
      updates.set(target.id, target);
  }

  // 只在进入页面、手动刷新或已装版本变化时读取远程目录。
  useEffect(() => {
    setCheck(undefined);
    if (!versions) return;
    const controller = new AbortController();
    const { signal } = controller;
    api("/plugins/updates", "GET", undefined, false, signal)
      .then((result) => {
        if (!signal.aborted) setCheck(result);
      })
      .catch((cause) => {
        if (!signal.aborted) setCheck({ updates: [], error: cause.message });
      });
    return () => controller.abort();
  }, [versions, overview?.index_url, reload]);

  useEffect(() => () => batch.current?.abort(), []);

  // 打开表单或执行写操作时暂停轮询，防止旧请求覆盖操作后的状态。
  useEffect(() => {
    if (dialog || busy || importing) return;
    const controller = new AbortController();
    const { signal } = controller;
    let timer: number;
    async function load() {
      let delay = 15000;
      try {
        // 批量更新后，首次轮询沿用刚核对过的安装状态。
        const result: Overview =
          verified.current ??
          (await api("/plugins", "GET", undefined, false, signal));
        if (signal.aborted) return;
        verified.current = null;
        if (result.plugins.some((p) => p.status === "starting")) delay = 2000;
        setOverview(result);
        setLoadError("");
      } catch (cause) {
        if (!signal.aborted) setLoadError((cause as Error).message);
      }
      if (!signal.aborted) timer = window.setTimeout(load, delay);
    }
    void load();
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, [dialog, busy, importing, reload]);

  function show(dialog: Dialog | null) {
    if (dialog) clearToasts();
    setDialog(dialog);
    setError("");
  }
  const close = () => show(null);

  function refresh() {
    setError("");
    setReload((n) => n + 1);
  }

  async function updateAll() {
    if (busy || batch.current || !updates.size) return;
    const controller = new AbortController();
    batch.current = controller;
    const { signal } = controller;
    const targets = Array.from(updates.values());
    clearToasts();
    setBusy(true);
    setError("");
    try {
      const failures = await installUpdates(targets, signal, (id, position) => {
        setProgress(
          `正在更新 ${position}/${targets.length} · ${installed.get(id)?.name ?? id}`,
        );
      });
      // 安装时断开连接，宿主仍会完成切换。按实际装载的版本确认结果。
      setProgress("正在核对安装版本…");
      const current: Overview = await api(
        "/plugins",
        "GET",
        undefined,
        false,
        signal,
      );
      if (signal.aborted) return;
      verified.current = current;
      const plugins = new Map(current.plugins.map((p) => [p.id, p]));
      const problems: string[] = [];
      for (const target of targets) {
        const plugin = plugins.get(target.id);
        if (
          plugin?.origin === "local" &&
          plugin.kind === target.kind &&
          plugin.version === target.version &&
          plugin.status === (plugin.enabled ? "ready" : "stopped")
        )
          continue;
        const message =
          failures.get(target.id) ?? `未能确认版本 ${target.version}`;
        problems.push(
          `${installed.get(target.id)?.name ?? target.id} · ${message}`,
        );
      }
      if (problems.length) {
        const count = targets.length - problems.length;
        setError(
          [`已更新 ${count}/${targets.length} 个插件`, ...problems].join("\n"),
        );
      } else {
        toast(`已更新 ${targets.length} 个插件`);
      }
    } catch (cause) {
      if (!signal.aborted) {
        setError(`更新中断，请重新检查更新。${(cause as Error).message}`);
        setReload((n) => n + 1);
      }
    } finally {
      batch.current = null;
      setProgress("");
      setBusy(false);
    }
  }

  async function apply(
    plugin: Plugin,
    action: Action,
    settings?: ReturnType<typeof readSettings>,
  ) {
    if (busy) return;
    clearToasts();
    setBusy(true);
    setError("");
    const path = "/plugins/" + encodeURIComponent(plugin.id);
    try {
      if (action === "uninstall") await api(path, "DELETE", {});
      else if (action === "settings")
        await api(path + "/settings", "PATCH", { settings });
      else await api(path + "/" + action, "POST", {});
      close();
      toast(plugin.name + " 已" + actions[action]);
    } catch (cause) {
      setError((cause as Error).message);
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      <div className="section-title plugin-heading">
        <div>
          <h2>
            已安装插件
            <button
              className="icon-button"
              aria-label="刷新插件状态并检查更新"
              title="刷新插件状态并检查更新"
              disabled={busy}
              onClick={refresh}
            >
              <RefreshCw
                size={16}
                className={busy && !progress ? "spin" : ""}
              />
            </button>
          </h2>
          {versions && !check?.error && !loadError && (
            <p className="plugin-update-status" role="status">
              {progress ||
                (!check
                  ? "正在检查更新…"
                  : updates.size
                    ? "更新期间，相关服务可能短暂中断。"
                    : "当前目录暂无可用更新")}
            </p>
          )}
        </div>
        <div className="plugin-toolbar">
          {versions && (
            <button
              className="outline"
              disabled={busy || !!loadError || !updates.size}
              onClick={() => void updateAll()}
            >
              {progress ? (
                <Loader2 size={16} className="spin" />
              ) : (
                <Download size={16} />
              )}
              一键更新{updates.size > 0 && `（${updates.size}）`}
            </button>
          )}
          <button
            className="primary"
            disabled={busy}
            onClick={() => show({ action: "install" })}
          >
            <Plus size={16} />
            安装插件
          </button>
        </div>
      </div>
      {loadError && <Notice kind="error">{loadError}</Notice>}
      {check?.error && (
        <Notice kind="error">
          检查更新失败。{check.error}
          <button className="inline-action" disabled={busy} onClick={refresh}>
            重试
          </button>
        </Notice>
      )}
      {error && !dialog && (
        <Notice kind="error">
          <span className="plugin-errors">{error}</span>
        </Notice>
      )}
      {!overview && !loadError && <Busy />}
      {overview && !overview.plugins.length && (
        <Notice>
          安装支持订阅导入的影视源插件后，可在这里导入订阅。使用外部播放器时，再安装对应的客户端服务插件。
        </Notice>
      )}
      <div className="subscription-list" aria-busy={busy}>
        {overview?.plugins.map((plugin) => (
          <article
            className="subscription plugin-row"
            key={plugin.id}
            aria-label={plugin.name}
          >
            <div className="icon-block">
              {plugin.kind === "source" ? (
                <Radio size={21} />
              ) : (
                <MonitorPlay size={21} />
              )}
            </div>
            <div className="subscription-main">
              <h3>
                {plugin.name}
                <span className={"plugin-status " + plugin.status}>
                  {statusLabel[plugin.status]}
                </span>
              </h3>
              <p>
                {plugin.id} · v{plugin.version}
                {updates.has(plugin.id) && (
                  <strong className="plugin-update-version">
                    {" → v"}
                    {updates.get(plugin.id)?.version}
                  </strong>
                )}
                {" · "}
                {originLabel[plugin.origin]}
              </p>
              <small>
                {plugin.kind === "source"
                  ? "影视源 · " + plugin.instances + " 个视频源"
                  : "客户端服务 · " + plugin.mounts.join("、")}
              </small>
              {plugin.message && <p className="text-error">{plugin.message}</p>}
            </div>
            <div className="plugin-actions">
              {plugin.kind === "source" &&
                plugin.status === "ready" &&
                typeof plugin.subscription_hint === "string" && (
                  <button
                    className="outline"
                    disabled={busy}
                    onClick={() =>
                      onImport({
                        id: plugin.id,
                        name: plugin.name,
                        hint: plugin.subscription_hint ?? "",
                      })
                    }
                  >
                    <Plus size={14} />
                    导入订阅
                  </button>
                )}
              {plugin.fields.length > 0 && (
                <button
                  className="ghost"
                  disabled={busy}
                  onClick={() => show({ action: "settings", plugin })}
                >
                  设置
                </button>
              )}
              {plugin.enabled && (
                <button
                  className="ghost"
                  disabled={busy}
                  onClick={() => void apply(plugin, "restart")}
                >
                  重启
                </button>
              )}
              {plugin.rollback && (
                <button
                  className="ghost"
                  disabled={busy}
                  onClick={() => show({ action: "rollback", plugin })}
                >
                  回滚
                </button>
              )}
              {plugin.origin === "local" && (
                <button
                  className="ghost"
                  disabled={busy}
                  onClick={() => show({ action: "uninstall", plugin })}
                >
                  <Trash2 size={14} />
                  卸载
                </button>
              )}
            </div>
            <button
              className={"switch" + (plugin.enabled ? " on" : "")}
              type="button"
              role="switch"
              aria-checked={plugin.enabled}
              aria-label={
                (plugin.enabled ? "停用" : "启用") + " " + plugin.name
              }
              disabled={busy}
              onClick={() => {
                if (plugin.enabled) show({ action: "disable", plugin });
                else void apply(plugin, "enable");
              }}
            >
              <i />
            </button>
          </article>
        ))}
      </div>
      {overview?.plugins.some((plugin) => plugin.instances > 0) && (
        <p className="plugin-help">
          在<a href="#/settings/sources">订阅与视频源</a>
          中分配订阅权限、启用或停用视频源。
        </p>
      )}
      {dialog?.action === "install" && (
        <InstallDialog indexUrl={overview?.index_url || ""} onClose={close} />
      )}
      {dialog?.action === "settings" && (
        <Modal onClose={close} locked={busy}>
          <form
            className="plugin-form"
            onSubmit={(event) => {
              event.preventDefault();
              void apply(
                dialog.plugin,
                "settings",
                readSettings(
                  dialog.plugin.fields,
                  new FormData(event.currentTarget),
                ),
              );
            }}
          >
            <h2>{dialog.plugin.name} 设置</h2>
            <PluginFields plugin={dialog.plugin} />
            {error && <Notice kind="error">{error}</Notice>}
            <button className="primary wide" disabled={busy}>
              保存设置
            </button>
          </form>
        </Modal>
      )}
      {dialog &&
        dialog.action !== "install" &&
        dialog.action !== "settings" && (
          <Confirm
            title={actions[dialog.action] + "「" + dialog.plugin.name + "」？"}
            action={actions[dialog.action]}
            busy={busy}
            onClose={close}
            onConfirm={() => void apply(dialog.plugin, dialog.action)}
          >
            {impact(dialog.plugin, dialog.action)}
            {error && (
              <span className="delete-error" role="alert">
                {error}
              </span>
            )}
          </Confirm>
        )}
    </>
  );
}
