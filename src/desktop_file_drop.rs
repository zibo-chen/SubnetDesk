use base::message_proto::{DesktopFileDrop, DesktopFileDropItem};
use hbb_common::{anyhow::Context, bail, ResultType};
use std::{collections::HashSet, path::Path};

const MAX_ITEMS: usize = 64;
const MAX_TEXT_BYTES: usize = 48 * 1024;

fn valid_items(drop: &DesktopFileDrop) -> bool {
    !drop.items.is_empty()
        && drop.items.len() <= MAX_ITEMS
        && drop
            .items
            .iter()
            .map(|item| item.path.len().saturating_add(item.name.len()))
            .fold(0usize, usize::saturating_add)
            <= MAX_TEXT_BYTES
        && drop.items.iter().all(|item| {
            !item.path.is_empty()
                && !item.path.contains('\0')
                && !item.name.is_empty()
                && !matches!(item.name.as_str(), "." | "..")
                && !item.name.contains(['/', '\0'])
        })
}

pub(crate) fn offer(conn_id: i32, paths: Vec<String>) -> ResultType<()> {
    if paths.len() > MAX_ITEMS {
        bail!("Select at most {MAX_ITEMS} items per drop");
    }
    let mut seen = HashSet::new();
    let mut drop = DesktopFileDrop::new();
    for path in paths {
        if !seen.insert(path.clone()) {
            continue;
        }
        let source = Path::new(&path);
        let name = source
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|_| source.is_absolute())
            .context("Each dropped item must be a file or folder")?
            .to_owned();
        let metadata = source.metadata().context("Could not read a dropped item")?;
        if !metadata.is_file() && !metadata.is_dir() {
            bail!("Each dropped item must be a file or folder");
        }
        drop.items.push(DesktopFileDropItem {
            path,
            name,
            directory: metadata.is_dir(),
            size: if metadata.is_dir() { 0 } else { metadata.len() },
            ..Default::default()
        });
    }
    if !valid_items(&drop) {
        bail!("The dropped file list is empty or too large");
    }
    crate::server::send_desktop_file_drop(conn_id, drop)
}

pub(crate) fn event_payload(drop: DesktopFileDrop) -> Option<String> {
    if !valid_items(&drop) {
        return None;
    }
    let items: Vec<_> = drop
        .items
        .into_iter()
        .map(|item| {
            serde_json::json!({
                "path": item.path,
                "name": item.name,
                "directory": item.directory,
                "size": item.size,
            })
        })
        .collect();
    serde_json::to_string(&items).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_names_and_oversized_batches() {
        let mut drop = DesktopFileDrop::new();
        let mut item = DesktopFileDropItem::new();
        item.path = "/home/user/file".into();
        item.name = "../file".into();
        drop.items.push(item.clone());
        assert!(event_payload(drop).is_none());

        item.name = "file".into();
        let mut drop = DesktopFileDrop::new();
        drop.items = vec![item.clone(); MAX_ITEMS + 1];
        assert!(event_payload(drop).is_none());

        let mut drop = DesktopFileDrop::new();
        item.path = "x".repeat(MAX_TEXT_BYTES + 1);
        drop.items.push(item);
        assert!(event_payload(drop).is_none());
    }
}
