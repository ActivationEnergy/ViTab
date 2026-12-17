//! Exercise save failures without exhausting the host filesystem.
#![cfg(unix)]

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{PermissionsExt, symlink};

use vitab::ops::TableView;
use vitab::table::DataTable;
use vitab::writer::{ExportScope, OverwritePolicy, commit_file_atomically, write_delimited};

/// Model a filesystem that accepts the data but reports allocation failure on flush.
struct FullOnFlush(File);

impl Write for FullOnFlush {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENOSPC))
    }
}

#[test]
fn late_enospc_neither_publishes_a_new_file_nor_replaces_the_original() {
    let table = DataTable::from_owned(None, vec![vec!["new data".into()]], b'\t', None);
    let view = TableView::initial(&table);
    for policy in [OverwritePolicy::CreateNew, OverwritePolicy::Replace] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.tsv");
        let replacing = policy == OverwritePolicy::Replace;
        if replacing {
            fs::write(&path, b"original").unwrap();
        }
        let error = commit_file_atomically(&path, policy, |file| {
            write_delimited(
                FullOnFlush(file),
                &table,
                &view,
                ExportScope::AllVisible,
                b'\t',
            )
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
        if replacing {
            assert_eq!(fs::read(&path).unwrap(), b"original");
        }
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            usize::from(replacing)
        );
    }
}

#[test]
fn read_only_link_destination_stays_untouched_and_retry_preserves_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("data.tsv");
    let link = dir.path().join("alias.tsv");
    fs::write(&target, b"original").unwrap();
    symlink("data.tsv", &link).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o400)).unwrap();

    let save = || {
        commit_file_atomically(&link, OverwritePolicy::Replace, |mut file| {
            file.write_all(b"saved")?;
            Ok(1)
        })
    };
    assert_eq!(save().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read(&target).unwrap(), b"original");
    assert!(link.is_symlink());

    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    save().unwrap();
    assert!(link.is_symlink());
    assert_eq!(fs::read(&target).unwrap(), b"saved");
    assert_eq!(
        target.metadata().unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn cli_partial_file_write_reports_failure_and_discards_staging_file() {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("input.tsv");
    let input = b"id\tvalue\n1\tlonger than the limit\n";
    fs::write(&source, input).unwrap();
    for name in [
        "data.tsv",
        "data.tsv.gz",
        "data.md",
        #[cfg(feature = "excel")]
        "data.xlsx",
    ] {
        let output = dir.path().join(name);
        fs::write(&output, b"original").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vitab"));
        cmd.arg(&source).arg("-o").arg(&output);
        // SAFETY: Scope both settings to the child before exec. No heap allocation
        // or locks. Ignoring SIGXFSZ makes the kernel return EFBIG after a short write.
        unsafe {
            cmd.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: 15,
                    rlim_max: 15,
                };
                if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
                    || libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let result = cmd.output().unwrap();
        assert_eq!(result.status.code(), Some(1), "{name}: {result:?}");
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            error.contains(&io::Error::from_raw_os_error(libc::EFBIG).to_string()),
            "{name}: {error}"
        );
        assert_eq!(fs::read(&source).unwrap(), input, "{name}");
        assert_eq!(fs::read(&output).unwrap(), b"original", "{name}");
        fs::remove_file(output).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "{name}");
    }
}
