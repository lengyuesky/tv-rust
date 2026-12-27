use std::{fs, path::Path};

use anyhow::Context;
use serde_json::{Value, json};

/// 测试只在自己的临时数据目录中安装已编译的原生程序。
pub fn install_plugin(dir: &Path, kind: &str, id: &str) -> anyhow::Result<()> {
    let relative = Path::new("plugins").join(kind).join(id);
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(&relative);
    let mut manifest: Value = serde_json::from_slice(&fs::read(source.join("plugin.json"))?)?;
    let target = dir.join(relative);
    fs::create_dir_all(target.join("bin"))?;
    let name = format!("tv-plugin-{id}");
    let compiled = Path::new(env!("CARGO_BIN_EXE_tv-rust")).with_file_name(&name);
    let executable = target.join("bin").join(&name);
    if fs::hard_link(&compiled, &executable).is_err() {
        fs::copy(&compiled, &executable)
            .with_context(|| format!("请先执行 cargo build --workspace --bins 构建 {name}"))?;
    }
    manifest["entry"] = json!({(tv_rust::plugin::target()):format!("bin/{name}")});
    fs::write(target.join("plugin.json"), serde_json::to_vec(&manifest)?)?;
    Ok(())
}
