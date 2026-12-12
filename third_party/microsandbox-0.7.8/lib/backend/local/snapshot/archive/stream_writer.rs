//! Async streaming output using the maintained `tar` header codec. Snapshot
//! members already have bounded, reviewed names and known lengths; the sparse
//! transport continues to write its explicit records through `get_mut`.
use std::{
    io,
    path::{Component, Path},
};
use tar::{EntryType, Header};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) struct Builder<W> {
    writer: W,
}
impl<W: AsyncWrite + Unpin> Builder<W> {
    pub(super) fn new(writer: W) -> Self {
        Self { writer }
    }
    pub(super) fn get_mut(&mut self) -> &mut W {
        &mut self.writer
    }
    pub(super) async fn append_data<P: AsRef<Path>, R: AsyncRead + Unpin>(
        &mut self,
        header: &mut Header,
        path: P,
        mut data: R,
    ) -> io::Result<()> {
        let path = path.as_ref();
        if path.components().any(|p| {
            matches!(
                p,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe archive member path",
            ));
        }
        if header.set_path(path).is_err() {
            let name = path.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 archive member path")
            })?;
            let mut long = Header::new_gnu();
            long.as_gnu_mut().expect("GNU header").name[..13].copy_from_slice(b"././@LongLink");
            long.set_entry_type(EntryType::GNULongName);
            long.set_mode(0o644);
            long.set_size(name.len() as u64 + 1);
            long.set_cksum();
            self.writer.write_all(long.as_bytes()).await?;
            self.writer.write_all(name.as_bytes()).await?;
            self.writer.write_all(&[0]).await?;
            self.pad(name.len() as u64 + 1).await?;
            header.set_path("long-member")?;
        }
        header.set_cksum();
        let size = header.size()?;
        self.writer.write_all(header.as_bytes()).await?;
        let read = tokio::io::copy(&mut (&mut data).take(size), &mut self.writer).await?;
        if read != size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "archive member shorter than its declared size",
            ));
        }
        self.pad(size).await
    }
    async fn pad(&mut self, size: u64) -> io::Result<()> {
        let padding = ((512 - size % 512) % 512) as usize;
        self.writer.write_all(&[0; 512][..padding]).await
    }
    pub(super) async fn into_inner(mut self) -> io::Result<W> {
        self.writer.write_all(&[0; 1024]).await?;
        self.writer.flush().await?;
        Ok(self.writer)
    }
}
