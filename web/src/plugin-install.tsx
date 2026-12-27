import { useEffect, useState } from "react";
import { ArrowLeft, Loader2 } from "lucide-react";
import { api } from "./api";
import { Busy, Modal, Notice, toast } from "./ui";

type Package = {
  id: string;
  name: string;
  kind: "source" | "service";
};

type Version = {
  version: string;
  protocol: number;
  url: string;
  sha256: string;
  size: number;
};

type CatalogItem = Package & { description: string; versions: Version[] };
type Preview = Package & {
  token: string;
  version: string;
  sha256: string;
  size: number;
  mounts: string[];
  installed_version: string | null;
};

const methods = { index: "插件目录", url: "下载地址", file: "本地文件" };
type Method = keyof typeof methods;

function sizeLabel(bytes: number) {
  if (bytes < 1024) return bytes + " B";
  if (bytes < 1024 ** 2) return (bytes / 1024).toFixed(1) + " KiB";
  return (bytes / 1024 ** 2).toFixed(1) + " MiB";
}

function PackageDetails({ info, source }: { info: Preview; source: string }) {
  return (
    <>
      <dl className="plugin-details">
        <dt>插件</dt>
        <dd>
          {info.name}（{info.id}）
        </dd>
        <dt>类型</dt>
        <dd>{info.kind === "source" ? "影视源" : "客户端服务"}</dd>
        <dt>版本</dt>
        <dd>
          {info.installed_version && <>{info.installed_version} → </>}
          {info.version}
        </dd>
        {info.mounts.length > 0 && (
          <>
            <dt>服务路径</dt>
            <dd>{info.mounts.join("、")}</dd>
          </>
        )}
        <dt>来源</dt>
        <dd>{source}</dd>
        <dt>包大小</dt>
        <dd>{sizeLabel(info.size)}</dd>
        <dt>SHA-256</dt>
        <dd>
          <code>{info.sha256}</code>
        </dd>
      </dl>
      <Notice>
        此插件会在你的服务器上运行本机程序。请核对来源和校验值，再确认安装。
      </Notice>
    </>
  );
}

function Catalog({
  indexUrl,
  onSelect,
  busy,
}: {
  indexUrl: string;
  onSelect: (item: CatalogItem, version: Version) => void;
  busy: boolean;
}) {
  const [items, setItems] = useState<CatalogItem[]>();
  const [error, setError] = useState("");
  const [reload, setReload] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    setError("");
    api("/plugins/index", "GET", undefined, false, controller.signal)
      .then((result) => {
        if (!controller.signal.aborted) setItems(result.plugins);
      })
      .catch((cause) => {
        if (!controller.signal.aborted) setError(cause.message);
      });
    return () => controller.abort();
  }, [reload]);
  if (error)
    return (
      <Notice kind="error">
        {error}。也可通过下载地址或本地文件安装。
        <button
          className="inline-action"
          onClick={() => setReload((n) => n + 1)}
        >
          重试
        </button>
      </Notice>
    );
  if (!items) return <Busy />;
  if (!items.length) return <p>目录暂无插件。可从下载地址或本地文件安装。</p>;
  return (
    <>
      {indexUrl && <p>目录来源 · {indexUrl}</p>}
      {items.map((item) => {
        const versions = item.versions.filter((v) => v.protocol === 1);
        return (
          <article key={item.id} className="plugin-catalog-item">
            <h3>{item.name}</h3>
            {typeof item.description === "string" && item.description && (
              <p>{item.description}</p>
            )}
            {versions.length ? (
              <form
                onSubmit={(event) => {
                  event.preventDefault();
                  const selected = new FormData(event.currentTarget).get(
                    "version",
                  );
                  onSelect(item, versions[Number(selected)]);
                }}
              >
                <select
                  name="version"
                  aria-label={item.name + " 版本"}
                  disabled={busy}
                >
                  {versions.map((v, i) => (
                    <option key={v.version} value={i}>
                      {v.version} · {sizeLabel(v.size)}
                    </option>
                  ))}
                </select>
                <button className="outline" disabled={busy}>
                  检查安装包
                </button>
              </form>
            ) : (
              <p>暂无兼容版本</p>
            )}
          </article>
        );
      })}
    </>
  );
}

export function InstallDialog({
  indexUrl,
  onClose,
}: {
  indexUrl: string;
  onClose: () => void;
}) {
  const [method, setMethod] = useState<Method>(indexUrl ? "index" : "file");
  const [preview, setPreview] = useState<Preview>();
  const [source, setSource] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  async function inspect(
    body:
      | File
      | {
          url: string;
          sha256?: string;
          id?: string;
          version?: string;
          kind?: string;
          size?: number;
        },
  ) {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      setSource(body instanceof File ? body.name : body.url);
      setPreview(await api("/plugins/preview", "POST", body));
    } catch (cause) {
      setError((cause as Error).message);
    } finally {
      setBusy(false);
    }
  }

  async function install(info: Preview) {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      await api("/plugins/install", "POST", { token: info.token });
      toast(info.name + " 已安装");
      onClose();
    } catch (cause) {
      setError((cause as Error).message);
    } finally {
      setBusy(false);
    }
  }

  return (
    <Modal locked={busy} onClose={onClose}>
      <div className="plugin-form" aria-busy={busy}>
        <h2>{preview ? "确认安装插件" : "安装插件"}</h2>
        {preview ? (
          <>
            <PackageDetails info={preview} source={source} />
            <div className="confirm-actions">
              <button
                className="outline"
                disabled={busy}
                onClick={() => {
                  setPreview(undefined);
                  setError("");
                }}
              >
                <ArrowLeft size={15} />
                返回
              </button>
              <button
                disabled={busy}
                className="primary"
                onClick={() => void install(preview)}
              >
                确认安装
              </button>
            </div>
          </>
        ) : (
          <>
            <div className="segmented">
              {(Object.keys(methods) as Method[]).map((id) => (
                <button
                  type="button"
                  key={id}
                  className={id === method ? "active" : ""}
                  aria-pressed={id === method}
                  disabled={busy}
                  onClick={() => {
                    setMethod(id);
                    setError("");
                  }}
                >
                  {methods[id]}
                </button>
              ))}
            </div>
            {method === "index" ? (
              <Catalog
                indexUrl={indexUrl}
                busy={busy}
                onSelect={({ id, kind }, { url, version, size, sha256 }) => {
                  void inspect({ id, kind, url, version, size, sha256 });
                }}
              />
            ) : (
              <form
                key={method}
                onSubmit={(event) => {
                  event.preventDefault();
                  const data = new FormData(event.currentTarget);
                  const file = data.get("file");
                  if (file instanceof File) void inspect(file);
                  else
                    void inspect({
                      url: String(data.get("url")).trim(),
                      sha256: String(data.get("sha256")).trim() || undefined,
                    });
                }}
              >
                {method === "url" ? (
                  <>
                    <label>
                      插件包地址
                      <input
                        required
                        type="url"
                        name="url"
                        placeholder="https://…/plugin.tar.gz"
                        disabled={busy}
                      />
                    </label>
                    <label>
                      SHA-256 校验值（选填）
                      <input
                        name="sha256"
                        pattern="[0-9a-fA-F]{64}"
                        title="请输入 64 位十六进制校验值"
                        autoComplete="off"
                        disabled={busy}
                      />
                    </label>
                  </>
                ) : (
                  <label>
                    选择插件包（.tar.gz）
                    <input
                      required
                      type="file"
                      name="file"
                      accept=".tar.gz,.tgz,application/gzip"
                      disabled={busy}
                    />
                  </label>
                )}
                <button className="primary wide" disabled={busy}>
                  检查安装包
                </button>
              </form>
            )}
          </>
        )}
        {busy && (
          <div className="plugin-progress" role="status">
            <Loader2 size={16} className="spin" />
            {preview ? "正在安装…" : "正在检查安装包…"}
          </div>
        )}
        {error && <Notice kind="error">{error}</Notice>}
      </div>
    </Modal>
  );
}
