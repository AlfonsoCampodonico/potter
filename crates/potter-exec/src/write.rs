//! Write layers: directories and inline files a plan carries (`COPY <<EOF`, `WORKDIR`), as a
//! deterministic layer.

use std::collections::BTreeMap;
use std::io::Write;

use potter_plan::GeneratedFile;

use crate::error::{BuildError, io};
use crate::tarball::{Meta, TarWriter};

/// `path` relative to `/`: absolute, without `.`, `..` or empty components (a directory may
/// end in `/`).
fn relative(path: &str, dir: bool) -> Result<String, BuildError> {
    let rel = path.trim_start_matches('/');
    let rel = if dir { rel.trim_end_matches('/') } else { rel };
    let bad = !path.starts_with('/')
        || (!dir && rel.is_empty())
        || (!rel.is_empty() && rel.split('/').any(|c| c.is_empty() || c == "." || c == ".."));
    if bad {
        let what = if dir { "directory" } else { "file" };
        return Err(BuildError::Plan(format!(
            "the {what} {path:?} must be an absolute path without `.` or `..`"
        )));
    }
    Ok(rel.to_string())
}

/// Writes a layer of `dirs` (0755) and `files` (each with its mode), all owned by `owner`, to
/// `out`. Their missing parents are root's, 0755.
pub fn build_write<W: Write>(
    dirs: &[String],
    files: &[GeneratedFile],
    owner: (u64, u64),
    epoch: u64,
    out: W,
) -> Result<W, BuildError> {
    let (uid, gid) = owner;
    let meta = |mode| Meta {
        mode,
        uid,
        gid,
        mtime: epoch,
    };
    // Path -> (the file's content, or `None` for a directory; its metadata).
    let mut layer: BTreeMap<String, (Option<&str>, Meta)> = BTreeMap::new();
    for d in dirs {
        let rel = relative(d, true)?;
        if !rel.is_empty() {
            layer.insert(rel, (None, meta(0o755)));
        }
    }
    for f in files {
        let rel = relative(&f.path, false)?;
        if layer.contains_key(&rel) {
            return Err(BuildError::Plan(format!(
                "the write step puts two entries at {:?}",
                f.path
            )));
        }
        layer.insert(rel, (Some(f.content.as_str()), meta(f.mode & 0o7777)));
    }
    let mut parents = Vec::new();
    for path in layer.keys() {
        for (i, _) in path.match_indices('/') {
            match layer.get(&path[..i]) {
                Some((Some(_), _)) => {
                    return Err(BuildError::Plan(format!(
                        "the write step puts /{path} below the file /{}",
                        &path[..i]
                    )));
                }
                Some((None, _)) => {}
                None => parents.push(path[..i].to_string()),
            }
        }
    }
    for p in parents {
        layer.insert(p, (None, Meta::root(0o755, epoch)));
    }

    let mut tar = TarWriter::new(out);
    for (path, (content, meta)) in &layer {
        match content {
            None => tar.dir(path, meta),
            Some(c) => tar.file(path, meta, c.len() as u64, &mut c.as_bytes()),
        }
        .map_err(io(format!("writing {path}")))?;
    }
    tar.finish().map_err(io("finishing the write layer"))
}

#[cfg(test)]
mod tests {
    use potter_plan::GeneratedFile;

    use super::*;

    /// (path, mode, uid, gid, kind, content) of every entry.
    fn listing(tar: &[u8]) -> Vec<(String, u32, u64, u64, char, String)> {
        let mut a = ::tar::Archive::new(tar);
        a.entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let h = e.header().clone();
                let kind = match h.entry_type() {
                    ::tar::EntryType::Directory => 'd',
                    ::tar::EntryType::Regular => 'f',
                    other => panic!("{other:?}"),
                };
                let mut content = String::new();
                std::io::Read::read_to_string(&mut e, &mut content).unwrap();
                (
                    e.path().unwrap().display().to_string(),
                    h.mode().unwrap() & 0o7777,
                    h.uid().unwrap(),
                    h.gid().unwrap(),
                    kind,
                    content,
                )
            })
            .collect()
    }

    fn conf() -> Vec<GeneratedFile> {
        vec![GeneratedFile {
            path: "/etc/a.conf".into(),
            content: "x".into(),
            mode: 0o644,
        }]
    }

    #[test]
    fn write_step_layer() {
        let tar = build_write(&["/app".into()], &conf(), (1000, 1000), 0, Vec::new()).unwrap();
        let d = |p: &str, o: u64| (p.to_string(), 0o755, o, o, 'd', String::new());
        assert_eq!(
            listing(&tar),
            [
                d("app", 1000),
                d("etc", 0),
                ("etc/a.conf".to_string(), 0o644, 1000, 1000, 'f', "x".to_string())
            ]
        );
        let again = build_write(&["/app".into()], &conf(), (1000, 1000), 0, Vec::new()).unwrap();
        assert_eq!(tar, again);
    }

    #[test]
    fn nested_dirs_and_files_get_their_parents_once() {
        let files = vec![GeneratedFile {
            path: "/app/conf/b".into(),
            content: "b".into(),
            mode: 0o600,
        }];
        let tar = build_write(&["/app/conf/".into(), "/".into()], &files, (5, 6), 9, Vec::new()).unwrap();
        let l: Vec<(String, u32, u64, u64)> = listing(&tar).into_iter().map(|e| (e.0, e.1, e.2, e.3)).collect();
        assert_eq!(
            l,
            [
                ("app".to_string(), 0o755, 0, 0),
                ("app/conf".to_string(), 0o755, 5, 6),
                ("app/conf/b".to_string(), 0o600, 5, 6)
            ]
        );
    }

    #[test]
    fn bad_paths_and_clashes_are_plan_errors() {
        for (dirs, path) in [
            (vec![], "etc/a"),
            (vec![], "/etc/../a"),
            (vec!["/x/./y".to_string()], "/a"),
            (vec!["/a".to_string()], "/a"),
            (vec![], "/a/b/"),
        ] {
            let files = vec![GeneratedFile {
                path: path.into(),
                content: String::new(),
                mode: 0o644,
            }];
            let err = build_write(&dirs, &files, (0, 0), 0, Vec::new()).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{dirs:?} {path}: {err}");
        }
    }
}
