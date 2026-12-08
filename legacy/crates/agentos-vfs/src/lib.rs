//! Scoped Virtual Filesystem (VFS) with path-traversal protection and an agent Memory/KV store.

use agentos_core::{KernelError, Result};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::sync::RwLock;

/// A sandboxed virtual filesystem rooted at a host directory.
#[derive(Debug, Clone)]
pub struct ScopedVfs {
    root: PathBuf,
}

impl ScopedVfs {
    /// Create a new [`ScopedVfs`] rooted at `root`, creating the directory if it does not exist.
    pub async fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root_path = root.as_ref();
        fs::create_dir_all(root_path).await?;
        let canonical = fs::canonicalize(root_path).await?;
        Ok(Self { root: canonical })
    }

    /// Return the canonical host root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a virtual path safely inside `self.root`, rejecting any traversal attempts.
    pub fn resolve(&self, virtual_path: &str) -> Result<PathBuf> {
        let trimmed = virtual_path.trim_start_matches('/');
        let mut rel = PathBuf::new();

        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(part) => rel.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(KernelError::InvalidPath(format!(
                        "path traversal or non-relative component in '{virtual_path}'"
                    )));
                }
            }
        }

        let candidate = self.root.join(&rel);
        // If the target or an existing ancestor exists on disk, verify canonical prefix to block symlink escapes.
        if let Ok(canon) = std::fs::canonicalize(&candidate)
            && !canon.starts_with(&self.root)
        {
            return Err(KernelError::InvalidPath(format!(
                "symlink escape detected for '{virtual_path}'"
            )));
        }

        Ok(candidate)
    }

    pub async fn read_bytes(&self, virtual_path: &str) -> Result<Vec<u8>> {
        let path = self.resolve(virtual_path)?;
        fs::read(&path)
            .await
            .map_err(|e| KernelError::VfsError(format!("read '{virtual_path}': {e}")))
    }

    pub async fn read_to_string(&self, virtual_path: &str) -> Result<String> {
        let path = self.resolve(virtual_path)?;
        fs::read_to_string(&path)
            .await
            .map_err(|e| KernelError::VfsError(format!("read '{virtual_path}': {e}")))
    }

    pub async fn write_bytes(&self, virtual_path: &str, data: &[u8]) -> Result<()> {
        let path = self.resolve(virtual_path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::write(&path, data)
            .await
            .map_err(|e| KernelError::VfsError(format!("write '{virtual_path}': {e}")))
    }

    pub async fn list_dir(&self, virtual_path: &str) -> Result<Vec<String>> {
        let path = self.resolve(virtual_path)?;
        let mut entries = fs::read_dir(&path)
            .await
            .map_err(|e| KernelError::VfsError(format!("list '{virtual_path}': {e}")))?;
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    pub async fn delete_file(&self, virtual_path: &str) -> Result<()> {
        let path = self.resolve(virtual_path)?;
        fs::remove_file(&path)
            .await
            .map_err(|e| KernelError::VfsError(format!("delete '{virtual_path}': {e}")))
    }

    pub async fn exists(&self, virtual_path: &str) -> Result<bool> {
        let path = self.resolve(virtual_path)?;
        Ok(fs::try_exists(&path).await.unwrap_or(false))
    }
}

type NamespaceMap = HashMap<String, HashMap<String, serde_json::Value>>;

/// Namespaced Key-Value memory store for agent state and shared context.
#[derive(Debug, Clone, Default)]
pub struct MemoryStore {
    inner: Arc<RwLock<NamespaceMap>>,
    persist_path: Option<PathBuf>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a [`MemoryStore`] backed by a JSON file on disk.
    pub async fn with_persistence(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let data = if fs::try_exists(&path).await.unwrap_or(false) {
            let raw = fs::read_to_string(&path).await?;
            serde_json::from_str(&raw)?
        } else {
            HashMap::new()
        };
        Ok(Self {
            inner: Arc::new(RwLock::new(data)),
            persist_path: Some(path),
        })
    }

    pub async fn set(
        &self,
        namespace: &str,
        key: impl Into<String>,
        value: serde_json::Value,
    ) -> Result<()> {
        let snapshot = {
            let mut guard = self.inner.write().await;
            guard
                .entry(namespace.to_string())
                .or_default()
                .insert(key.into(), value);
            if self.persist_path.is_some() {
                Some(guard.clone())
            } else {
                None
            }
        };
        if let (Some(path), Some(data)) = (&self.persist_path, snapshot) {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).await?;
            }
            let json = serde_json::to_string_pretty(&data)?;
            fs::write(path, json).await?;
        }
        Ok(())
    }

    pub async fn get(&self, namespace: &str, key: &str) -> Option<serde_json::Value> {
        let guard = self.inner.read().await;
        guard.get(namespace).and_then(|ns| ns.get(key).cloned())
    }

    pub async fn delete(&self, namespace: &str, key: &str) -> Result<bool> {
        let (removed, snapshot) = {
            let mut guard = self.inner.write().await;
            let removed = guard
                .get_mut(namespace)
                .and_then(|ns| ns.remove(key))
                .is_some();
            let snapshot = if removed && self.persist_path.is_some() {
                Some(guard.clone())
            } else {
                None
            };
            (removed, snapshot)
        };
        if let (Some(path), Some(data)) = (&self.persist_path, snapshot) {
            let json = serde_json::to_string_pretty(&data)?;
            fs::write(path, json).await?;
        }
        Ok(removed)
    }

    pub async fn list_keys(&self, namespace: &str) -> Vec<String> {
        let guard = self.inner.read().await;
        let mut keys: Vec<String> = guard
            .get(namespace)
            .map(|ns| ns.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn vfs_read_write_and_traversal_block() {
        let tmp = std::env::temp_dir().join(format!("agentos_vfs_{}", uuid_like()));
        let vfs = ScopedVfs::new(&tmp).await.unwrap();

        vfs.write_bytes("notes/hello.txt", b"hello agentos")
            .await
            .unwrap();
        let content = vfs.read_to_string("/notes/hello.txt").await.unwrap();
        assert_eq!(content, "hello agentos");

        let entries = vfs.list_dir("notes").await.unwrap();
        assert_eq!(entries, vec!["hello.txt"]);

        let err = vfs.resolve("../../etc/passwd").unwrap_err();
        assert!(matches!(err, KernelError::InvalidPath(_)));

        let _ = fs::remove_dir_all(&tmp).await;
    }

    #[tokio::test]
    async fn memory_store_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("agentos_mem_{}.json", uuid_like()));
        let mem = MemoryStore::with_persistence(&tmp).await.unwrap();
        mem.set("agent-1", "goal", json!("build os")).await.unwrap();
        assert_eq!(mem.get("agent-1", "goal").await, Some(json!("build os")));

        // Reload from disk.
        let mem2 = MemoryStore::with_persistence(&tmp).await.unwrap();
        assert_eq!(mem2.get("agent-1", "goal").await, Some(json!("build os")));

        let _ = fs::remove_file(&tmp).await;
    }

    fn uuid_like() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }
}
