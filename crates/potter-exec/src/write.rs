//! Write layers: directories and inline files a plan carries (`COPY <<EOF`, `WORKDIR`), as a
//! deterministic layer.

use std::collections::BTreeMap;
use std::io::Write;

use potter_plan::GeneratedFile;

use crate::error::{BuildError, io};
use crate::merge::{Below, Found};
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

/// Writes a layer of `files` (each with its mode) and `dirs`, owned by `owner`, to `out`, over
/// the filesystem `below`. As BuildKit's `mkdir -p` (WORKDIR) and `COPY` make them, the
/// directories `dirs` names and the parents of every entry are made 0755 and owned by `owner`
/// only when they are missing below; a directory that exists below is left alone. Paths are
/// resolved through the symlinks below.
pub fn build_write<W: Write>(
    dirs: &[String],
    files: &[GeneratedFile],
    owner: (u64, u64),
    epoch: u64,
    below: &Below,
    out: W,
) -> Result<W, BuildError> {
    let (uid, gid) = owner;
    let meta = |mode| Meta {
        mode,
        uid,
        gid,
        mtime: epoch,
    };
    // Path -> the file, or `None` for a directory.
    let mut layer: BTreeMap<String, Option<&GeneratedFile>> = BTreeMap::new();
    // Symlinks below on the way are followed, inside the image root, as BuildKit's mkdir and
    // copy follow them: nothing is written that would shadow a link with a directory.
    for d in dirs {
        let rel = below.resolve(&relative(d, true)?)?;
        if !rel.is_empty() {
            layer.insert(rel, None);
        }
    }
    for f in files {
        let mut rel = below.resolve(&relative(&f.path, false)?)?;
        // Onto a directory below (or the root), a file that has a name for it goes inside, as
        // `COPY` puts a file; one that has none would replace the directory, which is refused.
        if rel.is_empty() || below.find(&rel) == Found::Dir {
            match &f.name_in_dir {
                Some(name) => {
                    rel = if rel.is_empty() {
                        name.clone()
                    } else {
                        format!("{rel}/{name}")
                    }
                }
                None => {
                    return Err(BuildError::Plan(format!(
                        "cannot replace to directory {} with file",
                        f.path
                    )));
                }
            }
        }
        if rel.is_empty() || layer.contains_key(&rel) {
            return Err(BuildError::Plan(format!(
                "the write step cannot put {:?} there: another entry, or the root, is there",
                f.path
            )));
        }
        layer.insert(rel, Some(f));
    }
    let mut parents = Vec::new();
    for path in layer.keys() {
        for (i, _) in path.match_indices('/') {
            match layer.get(&path[..i]) {
                Some(Some(_)) => {
                    return Err(BuildError::Plan(format!(
                        "the write step puts /{path} below the file /{}",
                        &path[..i]
                    )));
                }
                Some(None) => {}
                None => parents.push(path[..i].to_string()),
            }
        }
    }
    for p in parents {
        layer.insert(p, None);
    }
    // Directories that exist below are left alone.
    layer.retain(|path, file| file.is_some() || below.find(path) != Found::Dir);

    let mut tar = TarWriter::new(out);
    for (path, file) in &layer {
        match file {
            None => tar.dir(path, &meta(0o755)),
            Some(f) => tar.file(
                path,
                &meta(f.mode & 0o7777),
                f.content.len() as u64,
                &mut f.content.as_bytes(),
            ),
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
            name_in_dir: None,
        }]
    }

    #[test]
    fn write_step_layer() {
        let tar = build_write(&["/app".into()], &conf(), (1000, 1000), 0, &Below::empty(), Vec::new()).unwrap();
        let d = |p: &str, o: u64| (p.to_string(), 0o755, o, o, 'd', String::new());
        assert_eq!(
            listing(&tar),
            [
                d("app", 1000),
                // Made as BuildKit's `mkdir -p` makes it: with the owner.
                d("etc", 1000),
                ("etc/a.conf".to_string(), 0o644, 1000, 1000, 'f', "x".to_string())
            ]
        );
        let again = build_write(&["/app".into()], &conf(), (1000, 1000), 0, &Below::empty(), Vec::new()).unwrap();
        assert_eq!(tar, again);
    }

    #[test]
    fn nested_dirs_and_files_get_their_parents_once() {
        let files = vec![GeneratedFile {
            path: "/app/conf/b".into(),
            content: "b".into(),
            mode: 0o600,
            name_in_dir: None,
        }];
        let tar = build_write(
            &["/app/conf/".into(), "/".into()],
            &files,
            (5, 6),
            9,
            &Below::empty(),
            Vec::new(),
        )
        .unwrap();
        let l: Vec<(String, u32, u64, u64)> = listing(&tar).into_iter().map(|e| (e.0, e.1, e.2, e.3)).collect();
        assert_eq!(
            l,
            [
                ("app".to_string(), 0o755, 5, 6),
                ("app/conf".to_string(), 0o755, 5, 6),
                ("app/conf/b".to_string(), 0o600, 5, 6)
            ]
        );
    }

    #[test]
    fn directories_below_are_left_alone() {
        // WORKDIR /tmp over an image with /tmp: nothing to write.
        let below = Below::with(&[("tmp", None), ("etc", None), ("var", None)]);
        let tar = build_write(&["/tmp".into()], &[], (1000, 1000), 0, &below, Vec::new()).unwrap();
        assert_eq!(listing(&tar), []);
        // Only what is missing is made.
        let tar = build_write(&["/var/www/html".into()], &conf(), (33, 33), 0, &below, Vec::new()).unwrap();
        let l: Vec<(String, u64)> = listing(&tar).into_iter().map(|e| (e.0, e.2)).collect();
        assert_eq!(
            l,
            [
                ("etc/a.conf".to_string(), 33),
                ("var/www".to_string(), 33),
                ("var/www/html".to_string(), 33)
            ]
        );
    }

    #[test]
    fn paths_are_written_through_symlinks_below() {
        // A merged-usr base: /lib and /bin are links into /usr, one climbing out of the root.
        let below = Below::with(&[
            ("usr", None),
            ("usr/lib", None),
            ("lib", Some("usr/lib")),
            ("bin", Some("../../usr/bin")),
        ]);
        let files = vec![GeneratedFile {
            path: "/bin/tool".into(),
            content: "t".into(),
            mode: 0o755,
            name_in_dir: None,
        }];
        let tar = build_write(&["/lib/app".into()], &files, (7, 7), 0, &below, Vec::new()).unwrap();
        let l: Vec<String> = listing(&tar).into_iter().map(|e| e.0).collect();
        assert_eq!(l, ["usr/bin", "usr/bin/tool", "usr/lib/app"]);
    }

    #[test]
    fn a_heredoc_onto_a_directory_below_goes_inside_it() {
        // `COPY <<EOF /etc`: `/etc` is a directory below, so the file is `/etc/EOF`.
        let below = Below::with(&[("etc", None), ("top", Some("/"))]);
        let file = |path: &str, name: Option<&str>| GeneratedFile {
            path: path.into(),
            content: "x".into(),
            mode: 0o644,
            name_in_dir: name.map(Into::into),
        };
        let tar = build_write(&[], &[file("/etc", Some("EOF"))], (0, 0), 0, &below, Vec::new()).unwrap();
        let l: Vec<(String, char)> = listing(&tar).into_iter().map(|e| (e.0, e.4)).collect();
        assert_eq!(l, [("etc/EOF".to_string(), 'f')]);
        // Through a link to the root, into the root.
        let tar = build_write(&[], &[file("/top", Some("EOF"))], (0, 0), 0, &below, Vec::new()).unwrap();
        let l: Vec<String> = listing(&tar).into_iter().map(|e| e.0).collect();
        assert_eq!(l, ["EOF"]);
        // Not a directory below: the path itself.
        let tar = build_write(
            &[],
            &[file("/etc/app.conf", Some("EOF"))],
            (0, 0),
            0,
            &below,
            Vec::new(),
        )
        .unwrap();
        let l: Vec<String> = listing(&tar).into_iter().map(|e| e.0).collect();
        assert_eq!(l, ["etc/app.conf"]);
        // A file with no name for it never replaces the directory.
        let err = build_write(&[], &[file("/etc", None)], (0, 0), 0, &below, Vec::new()).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(
            err.to_string().contains("cannot replace to directory /etc with file"),
            "{err}"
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
                name_in_dir: None,
            }];
            let err = build_write(&dirs, &files, (0, 0), 0, &Below::empty(), Vec::new()).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{dirs:?} {path}: {err}");
        }
    }
}
