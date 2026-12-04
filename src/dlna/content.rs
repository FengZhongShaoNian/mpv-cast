//! ContentDirectory 浏览：把本地视频库组织成 DLNA 控制端可浏览的目录树。
use crate::app::AppState;
use crate::config::mime_for;
use crate::dlna::soap;
use crate::library::MediaItem;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

const DIDL_HEADER: &str = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/">"#;

pub struct BrowseResult {
    pub didl: String,
    pub returned: usize,
    pub total: usize,
    pub update_id: u32,
}

#[derive(Default)]
struct Folder {
    id: String,
    parent: String,
    name: String,
    dirs: BTreeMap<String, String>,
    items: Vec<String>,
}

#[derive(Default)]
struct Tree {
    folders: HashMap<String, Folder>,
    root_children: Vec<String>,
    /// item id -> 真实父目录 id
    item_parent: HashMap<String, String>,
    all_items: Vec<String>,
}

pub fn browse(
    st: &AppState,
    object_id: &str,
    browse_flag: &str,
    starting_index: usize,
    requested_count: usize,
    sort_criteria: &str,
) -> Result<BrowseResult, (u32, String)> {
    let items = st.library.items();
    let roots = st.library.roots();
    let tree = build_tree(&roots, &items);
    let update_id = st.library.version() as u32;
    let base = &st.base_url;

    if browse_flag.eq_ignore_ascii_case("BrowseMetadata") {
        let didl = match object_id {
            "0" => format!(
                "{DIDL_HEADER}{}</DIDL-Lite>",
                container_xml(
                    "0",
                    "-1",
                    &st.config.server.name,
                    0,
                    tree.root_children.len() + 1,
                    "object.container.storageFolder"
                )
            ),
            "all" => {
                let total = tree.all_items.len();
                format!(
                    "{DIDL_HEADER}{}</DIDL-Lite>",
                    container_xml(
                        "all",
                        "0",
                        "全部视频",
                        total,
                        total,
                        "object.container.storageFolder"
                    )
                )
            }
            other => {
                if let Some(folder) = tree.folders.get(other) {
                    let total = folder.dirs.len() + folder.items.len();
                    format!(
                        "{DIDL_HEADER}{}</DIDL-Lite>",
                        container_xml(
                            &folder.id,
                            &folder.parent,
                            &folder.name,
                            total,
                            total,
                            "object.container.storageFolder"
                        )
                    )
                } else if let Some(item) = items.iter().find(|i| i.id == other) {
                    let parent = tree
                        .item_parent
                        .get(&item.id)
                        .cloned()
                        .unwrap_or_else(|| "0".to_string());
                    format!("{DIDL_HEADER}{}</DIDL-Lite>", item_xml(item, &parent, base))
                } else {
                    return Err((701, "找不到指定的对象".to_string()));
                }
            }
        };
        return Ok(BrowseResult {
            didl,
            returned: 1,
            total: 1,
            update_id,
        });
    }

    if !browse_flag.eq_ignore_ascii_case("BrowseDirectChildren") {
        return Err((402, "不支持的 BrowseFlag".to_string()));
    }

    enum Child {
        Folder(String),
        Item(usize),
    }
    let mut children: Vec<Child> = Vec::new();
    let mut folder_titles: Vec<(String, String)> = Vec::new();

    match object_id {
        "0" => {
            folder_titles.push(("all".to_string(), "全部视频".to_string()));
            for id in &tree.root_children {
                if let Some(f) = tree.folders.get(id) {
                    folder_titles.push((f.id.clone(), f.name.clone()));
                }
            }
        }
        "all" => {
            for id in &tree.all_items {
                if let Some(idx) = items.iter().position(|i| &i.id == id) {
                    children.push(Child::Item(idx));
                }
            }
        }
        other => {
            let Some(folder) = tree.folders.get(other) else {
                return Err((701, "找不到指定的容器".to_string()));
            };
            for id in folder.dirs.values() {
                if let Some(f) = tree.folders.get(id) {
                    folder_titles.push((f.id.clone(), f.name.clone()));
                }
            }
            for id in &folder.items {
                if let Some(idx) = items.iter().position(|i| &i.id == id) {
                    children.push(Child::Item(idx));
                }
            }
        }
    }

    folder_titles.sort_by_key(|a| a.1.to_lowercase());
    let mut ordered: Vec<Child> = Vec::new();
    for (id, _) in &folder_titles {
        ordered.push(Child::Folder(id.clone()));
    }
    ordered.extend(children);

    if !sort_criteria.is_empty() {
        // 支持 -dc:title / +dc:title，其余排序忽略。
        if sort_criteria.contains("dc:title") && sort_criteria.trim_start().starts_with('-') {
            let mut folders = Vec::new();
            let mut vids = Vec::new();
            for child in ordered {
                match child {
                    Child::Folder(id) => folders.push(id),
                    Child::Item(i) => vids.push(i),
                }
            }
            folders.sort_by(|a, b| {
                let an = tree
                    .folders
                    .get(a)
                    .map(|f| f.name.clone())
                    .unwrap_or_default();
                let bn = tree
                    .folders
                    .get(b)
                    .map(|f| f.name.clone())
                    .unwrap_or_default();
                bn.to_lowercase().cmp(&an.to_lowercase())
            });
            vids.sort_by(|a, b| {
                items[*b]
                    .title
                    .to_lowercase()
                    .cmp(&items[*a].title.to_lowercase())
            });
            ordered = folders.into_iter().map(Child::Folder).collect();
            ordered.extend(vids.into_iter().map(Child::Item));
        }
    }

    let total = ordered.len();
    let start = starting_index.min(total);
    let count = if requested_count == 0 {
        total - start
    } else {
        requested_count.min(total - start)
    };
    let page = &ordered[start..start + count];

    let mut didl = String::from(DIDL_HEADER);
    let mut returned = 0usize;
    for child in page {
        match child {
            Child::Folder(id) => {
                if id == "all" {
                    didl.push_str(&container_xml(
                        "all",
                        "0",
                        "全部视频",
                        0,
                        tree.all_items.len(),
                        "object.container.storageFolder",
                    ));
                } else if let Some(folder) = tree.folders.get(id) {
                    let n = folder.dirs.len() + folder.items.len();
                    didl.push_str(&container_xml(
                        &folder.id,
                        &folder.parent,
                        &folder.name,
                        n,
                        n,
                        "object.container.storageFolder",
                    ));
                }
            }
            Child::Item(idx) => {
                let item = &items[*idx];
                let parent = tree
                    .item_parent
                    .get(&item.id)
                    .cloned()
                    .unwrap_or_else(|| "0".to_string());
                didl.push_str(&item_xml(item, &parent, base));
            }
        }
        returned += 1;
    }
    didl.push_str("</DIDL-Lite>");

    Ok(BrowseResult {
        didl,
        returned,
        total,
        update_id,
    })
}

fn build_tree(roots: &[PathBuf], items: &[MediaItem]) -> Tree {
    let mut tree = Tree::default();
    for root in roots {
        let root_id = folder_id(root);
        let name = root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| root.to_string_lossy().to_string());
        tree.folders
            .entry(root_id.clone())
            .or_insert_with(|| Folder {
                id: root_id.clone(),
                parent: "0".to_string(),
                name: name.clone(),
                ..Default::default()
            });
        tree.root_children.push(root_id);
    }
    tree.root_children.sort_by(|a, b| {
        let an = tree
            .folders
            .get(a)
            .map(|f| f.name.clone())
            .unwrap_or_default();
        let bn = tree
            .folders
            .get(b)
            .map(|f| f.name.clone())
            .unwrap_or_default();
        an.to_lowercase().cmp(&bn.to_lowercase())
    });

    for item in items {
        tree.all_items.push(item.id.clone());
        let parent_dir = item.path.parent().unwrap_or(Path::new("/"));
        let root = roots
            .iter()
            .filter(|r| parent_dir.starts_with(r))
            .max_by_key(|r| r.as_os_str().len());
        let mut parent_id = "0".to_string();
        if let Some(root) = root {
            let rel = parent_dir.strip_prefix(root).unwrap_or(Path::new(""));
            let mut cur = root.clone();
            let root_id = folder_id(root);
            let root_name = root
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| root.to_string_lossy().to_string());
            tree.folders
                .entry(root_id.clone())
                .or_insert_with(|| Folder {
                    id: root_id.clone(),
                    parent: "0".to_string(),
                    name: root_name,
                    ..Default::default()
                });
            parent_id = root_id;
            for comp in rel.components() {
                cur.push(comp);
                let name = comp.as_os_str().to_string_lossy().to_string();
                let id = folder_id(&cur);
                tree.folders.entry(id.clone()).or_insert_with(|| Folder {
                    id: id.clone(),
                    parent: parent_id.clone(),
                    name: name.clone(),
                    ..Default::default()
                });
                tree.folders
                    .get_mut(&parent_id)
                    .map(|f| f.dirs.insert(name, id.clone()));
                parent_id = id;
            }
        }
        if let Some(folder) = tree.folders.get_mut(&parent_id) {
            folder.items.push(item.id.clone());
        }
        tree.item_parent.insert(item.id.clone(), parent_id);
    }
    tree
}

fn folder_id(path: &Path) -> String {
    format!(
        "d{}",
        &blake3::hash(path.to_string_lossy().as_bytes()).to_hex()[..16]
    )
}

fn container_xml(
    id: &str,
    parent: &str,
    title: &str,
    _child_count_hint: usize,
    child_count: usize,
    class: &str,
) -> String {
    format!(
        r#"<container id="{}" parentID="{}" restricted="1" searchable="0" childCount="{}"><dc:title>{}</dc:title><upnp:class>{}</upnp:class></container>"#,
        soap::attr_escape(id),
        soap::attr_escape(parent),
        child_count,
        soap::xml_escape(title),
        class
    )
}

fn item_xml(item: &MediaItem, parent: &str, base_url: &str) -> String {
    let mime = mime_for(&item.path);
    let size = item.size;
    let duration = soap::format_time(item.duration);
    let duration_attr = if item.duration > 0.0 {
        format!(r#" duration="{duration}""#)
    } else {
        String::new()
    };
    let resolution_attr = if item.width > 0 && item.height > 0 {
        format!(r#" resolution="{}x{}""#, item.width, item.height)
    } else {
        String::new()
    };
    let stream = format!("{}/media/{}", base_url, item.id);
    let thumb = format!("{}/thumb/{}", base_url, item.id);
    let date = chrono::DateTime::from_timestamp(item.mtime, 0)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%S").to_string())
        .unwrap_or_default();
    let protocol = format!(
        "http-get:*:{}:DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000",
        mime
    );
    format!(
        r#"<item id="{id}" parentID="{parent}" restricted="1"><dc:title>{title}</dc:title><dc:date>{date}</dc:date><upnp:class>object.item.videoItem</upnp:class><res protocolInfo="{protocol}" size="{size}"{duration_attr}{resolution_attr}>{stream}</res><res protocolInfo="http-get:*:image/jpeg:*">{thumb}</res></item>"#,
        id = soap::attr_escape(&item.id),
        parent = soap::attr_escape(parent),
        title = soap::xml_escape(&item.title),
        date = date,
        protocol = protocol,
        size = size,
        duration_attr = duration_attr,
        resolution_attr = resolution_attr,
        stream = soap::xml_escape(&stream),
        thumb = soap::xml_escape(&thumb),
    )
}

/// 简化版 ContentDirectory Search：支持 `dc:title contains "关键词"` 之类的条件。
pub fn search(
    st: &AppState,
    criteria: &str,
    starting_index: usize,
    requested_count: usize,
    sort_criteria: &str,
) -> Result<BrowseResult, (u32, String)> {
    let items = st.library.items();
    let roots = st.library.roots();
    let tree = build_tree(&roots, &items);
    let update_id = st.library.version() as u32;
    let terms = extract_search_terms(criteria);
    let mut matched: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            if terms.is_empty() {
                return true;
            }
            let haystack = format!(
                "{}\n{}\n{}\n{}",
                item.title, item.file_name, item.root, item.rel_dir
            )
            .to_lowercase();
            terms
                .iter()
                .any(|term| haystack.contains(&term.to_lowercase()))
        })
        .map(|(idx, _)| idx)
        .collect();
    if sort_criteria.trim_start().starts_with('-') && sort_criteria.contains("dc:title") {
        matched.sort_by(|a, b| {
            items[*b]
                .title
                .to_lowercase()
                .cmp(&items[*a].title.to_lowercase())
        });
    } else {
        matched.sort_by(|a, b| {
            items[*a]
                .title
                .to_lowercase()
                .cmp(&items[*b].title.to_lowercase())
        });
    }
    let total = matched.len();
    let start = starting_index.min(total);
    let count = if requested_count == 0 {
        total - start
    } else {
        requested_count.min(total - start)
    };
    let mut didl = String::from(DIDL_HEADER);
    for idx in &matched[start..start + count] {
        let item = &items[*idx];
        let parent = tree
            .item_parent
            .get(&item.id)
            .cloned()
            .unwrap_or_else(|| "0".to_string());
        didl.push_str(&item_xml(item, &parent, &st.base_url));
    }
    didl.push_str("</DIDL-Lite>");
    Ok(BrowseResult {
        didl,
        returned: count,
        total,
        update_id,
    })
}

fn extract_search_terms(criteria: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = criteria;
    while let Some(start) = rest.find('"') {
        rest = &rest[start + 1..];
        if let Some(end) = rest.find('"') {
            let value = rest[..end].trim();
            if !value.is_empty()
                && !value.eq_ignore_ascii_case("object.item.videoItem")
                && !value.eq_ignore_ascii_case("object.item")
            {
                out.push(value.to_string());
            }
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    out
}
