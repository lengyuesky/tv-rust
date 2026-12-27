import { useEffect, useState } from "react";
import {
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

  // 打开表单或执行写操作时暂停轮询，防止旧请求覆盖操作后的状态。
  useEffect(() => {
    if (dialog || busy || importing) return;
    const controller = new AbortController();
    const { signal } = controller;
    let timer: number;
    async function load() {
      let delay = 15000;
      try {
        const result: Overview = await api(
          "/plugins",
          "GET",
          undefined,
          false,
          signal,
        );
        if (signal.aborted) return;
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
        <h2>
          已安装插件
          <button
            className="icon-button"
            aria-label="刷新插件状态"
            disabled={busy}
            onClick={() => setReload((n) => n + 1)}
          >
            {busy ? (
              <Loader2 size={16} className="spin" />
            ) : (
              <RefreshCw size={16} />
            )}
          </button>
        </h2>
        <button
          className="primary"
          disabled={busy}
          onClick={() => show({ action: "install" })}
        >
          <Plus size={16} />
          安装插件
        </button>
      </div>
      {loadError && <Notice kind="error">{loadError}</Notice>}
      {error && !dialog && <Notice kind="error">{error}</Notice>}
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
                {plugin.id} · v{plugin.version} · {originLabel[plugin.origin]}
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
