use nanocode_process_contracts::{FileHost, ProcessFuture};
use std::io::Write;
use std::path::Path;

#[derive(Clone, Copy, Default)]
pub struct LocalFiles;

fn read_local(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn write_local(path: &Path, bytes: &[u8], append: bool) -> Result<(), String> {
    if append {
        if let Some(p) = path.parent()
            && !p.as_os_str().is_empty()
        {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(bytes))
            .map_err(|e| e.to_string())
    } else {
        nanocode_platform::fs_tools::write_file_creating_parents(path, bytes)
            .map_err(|e| e.to_string())
    }
}

impl FileHost for LocalFiles {
    fn read<'a>(&'a self, path: &'a Path) -> ProcessFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            read_local(path)?
                .map(|b| String::from_utf8(b).map_err(|e| e.to_string()))
                .transpose()
        })
    }

    fn write<'a>(
        &'a self,
        path: &'a Path,
        contents: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move { write_local(path, contents.as_bytes(), false) })
    }

    fn remove<'a>(&'a self, path: &'a Path) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move { std::fs::remove_file(path).map_err(|e| e.to_string()) })
    }

    fn append<'a>(
        &'a self,
        path: &'a Path,
        contents: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move { write_local(path, contents.as_bytes(), true) })
    }

    fn read_bytes<'a>(
        &'a self,
        path: &'a Path,
    ) -> ProcessFuture<'a, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move { read_local(path) })
    }

    fn write_bytes<'a>(
        &'a self,
        path: &'a Path,
        bytes: &'a [u8],
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move { write_local(path, bytes, false) })
    }
}
