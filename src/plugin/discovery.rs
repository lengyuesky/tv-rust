use std::{
    collections::BTreeSet,
    env, fs,
    io::ErrorKind,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use tv_plugin_proto::{MANIFEST_FILE, PluginKind, PluginManifest, valid_id};

const KINDS: [PluginKind; 2] = [PluginKind::Source, PluginKind::Service];

pub fn target() -> String {
    let arch = match env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{}-{arch}", env::consts::OS)
}

#[derive(Clone)]
pub(super) struct Package {
    pub manifest: PluginManifest,
    pub directory: PathBuf,
    pub origin: &'static str,
    development_bin: Option<PathBuf>,
}

impl Package {
    pub fn mounts(&self) -> impl Iterator<Item = &str> {
        self.manifest
            .service
            .iter()
            .flat_map(|service| service.mounts.iter().map(|mount| mount.path()))
    }

    pub fn executable(&self) -> Result<PathBuf> {
        let mut path = if let Some(directory) = &self.development_bin {
            // cargo build 的可执行文件与宿主同级，开发机器可以是 macOS。
            directory.join(format!("tv-plugin-{}", self.manifest.id))
        } else {
            let entry = self
                .manifest
                .entry
                .get(&target())
                .context("插件缺少本机架构的入口")?;
            let mut path = self.directory.clone();
            for component in Path::new(entry).components() {
                path.push(component);
                ensure!(
                    !fs::symlink_metadata(&path)
                        .context("插件入口不存在")?
                        .is_symlink(),
                    "插件入口不能包含符号链接"
                );
            }
            path
        };
        if self.development_bin.is_some()
            && !path.exists()
            && let Some(entry) = self.manifest.entry.values().next()
        {
            path.set_file_name(Path::new(entry).file_name().context("插件入口文件名无效")?);
        }
        let metadata = fs::symlink_metadata(&path).context("未找到插件程序，请先构建插件")?;
        ensure!(
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
            "插件入口必须是可执行文件"
        );
        Ok(path)
    }
}

pub(super) struct Directory {
    path: PathBuf,
    origin: &'static str,
    development_bin: Option<PathBuf>,
}

impl Directory {
    pub fn roots(data_dir: &Path) -> Result<Vec<Self>> {
        let mut roots = vec![Self {
            path: data_dir.join("plugins"),
            origin: "local",
            development_bin: None,
        }];
        if let Some(root) = env::var_os("TV_BUNDLED_PLUGINS") {
            if !root.is_empty() {
                roots.push(Self {
                    path: std::path::absolute(root)?,
                    origin: "bundled",
                    development_bin: None,
                });
            }
        } else if cfg!(debug_assertions) {
            let executable = env::current_exe()?;
            let mut directory = executable.parent().context("无法定位调试目录")?;
            if directory.ends_with("deps") {
                directory = directory.parent().context("无法定位测试程序目录")?;
            }
            roots.push(Self {
                path: Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins"),
                origin: "development",
                development_bin: Some(directory.to_owned()),
            });
        }
        Ok(roots)
    }

    pub fn discover(&self, ids: &mut BTreeSet<String>) -> Result<()> {
        for kind in KINDS {
            let path = self.path.join(kind.directory());
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e).context("读取插件目录失败"),
            };
            for entry in entries {
                let entry = entry?;
                if entry.file_type()?.is_dir()
                    && let Ok(name) = entry.file_name().into_string()
                    && valid_id(&name)
                {
                    ids.insert(name);
                }
            }
        }
        Ok(())
    }

    pub fn resolve(&self, id: &str) -> Result<Option<Package>> {
        ensure!(valid_id(id), "插件 ID 无效");
        let mut package = None;
        for kind in KINDS {
            let group = self.path.join(kind.directory());
            let directory = group.join(id);
            let metadata = match fs::symlink_metadata(&directory) {
                Ok(value) => value,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e).context("无法读取插件目录"),
            };
            ensure!(package.is_none(), "插件 ID 已被其他类型占用");
            ensure!(
                metadata.is_dir() && fs::symlink_metadata(&group)?.is_dir(),
                "插件目录不能是符号链接"
            );
            let file = directory.join(MANIFEST_FILE);
            let metadata = fs::symlink_metadata(&file).context("未找到插件清单")?;
            ensure!(
                metadata.is_file() && metadata.len() <= 256 * 1024,
                "插件清单必须是 256 KiB 以内的普通文件"
            );
            let manifest: PluginManifest =
                serde_json::from_slice(&fs::read(&file)?).context("插件清单 JSON 无效")?;
            manifest.validate()?;
            ensure!(
                manifest.id == id && manifest.kind == kind,
                "插件清单与所在目录不一致"
            );
            package = Some(Package {
                manifest,
                directory,
                origin: self.origin,
                development_bin: self.development_bin.clone(),
            });
        }
        Ok(package)
    }
}
