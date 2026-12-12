//! Mermaid diagram emission for the --mermaid output mode.

use std::{io, path::Path};

use crate::tree::entries;

pub(crate) fn print_mermaid(root: &Path, depth: usize) -> io::Result<()> {
    let root_id = mermaid_id(".");
    println!("flowchart TD");
    println!(
        "    {}[\"{}\"]",
        root_id,
        mermaid_label(
            root.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref()
        )
    );
    mermaid_children(root, root, &root_id, depth)
}

pub(crate) fn mermaid_children(root: &Path, path: &Path, parent: &str, depth: usize) -> io::Result<()> {
    if depth == 0 {
        return Ok(());
    }
    let mut children = entries(path)?;
    children.sort_by_key(|entry| entry.modified);
    for child in children {
        let key = child
            .path
            .strip_prefix(root)
            .unwrap_or(&child.path)
            .to_string_lossy();
        let id = mermaid_id(&key);
        let mut label = child
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if child.is_dir {
            label.push('/');
        }
        println!("    {}[\"{}\"]", id, mermaid_label(&label));
        println!("    {} --> {}", parent, id);
        if child.is_dir {
            mermaid_children(root, &child.path, &id, depth - 1)?;
        }
    }
    Ok(())
}

pub(crate) fn mermaid_id(value: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("n_{hash:016x}")
}

pub(crate) fn mermaid_label(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            '"' => ' ',
            '\n' | '\r' | '\t' => ' ',
            ch if ch.is_control() => ' ',
            ch => ch,
        })
        .collect()
}
