export async function api(
  path: string,
  method = "GET",
  data?: unknown,
  keepalive = false,
  signal?: AbortSignal,
): Promise<any> {
  const binary = data instanceof Blob;
  const r = await fetch("/api" + path, {
    method,
    credentials: "same-origin",
    headers: {
      "Content-Type": binary ? "application/octet-stream" : "application/json",
      "X-TV-Request": "1",
    },
    body: binary ? data : JSON.stringify(data),
    keepalive,
    signal,
  });
  if (r.status === 204) return;
  const value = await r.json().catch(() => {
    throw new Error(
      r.status === 413 ? "上传的文件过大" : `服务响应异常（${r.status}）`,
    );
  });
  if (!r.ok)
    throw Object.assign(new Error(value.error || `请求失败（${r.status}）`), {
      status: r.status,
    });
  return value;
}
