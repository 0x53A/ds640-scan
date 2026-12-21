//! Keep a snapshot so previews and saves always refer to the same image objects.
use crate::{export::Encoded, worker};
use std::{
    io::{BufRead, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
};

#[derive(Clone)]
pub struct Document {
    pub path: PathBuf,
    pub data: Arc<[u8]>,
    pub sizes: Vec<u64>,
}

impl Document {
    pub fn open(path: PathBuf) -> Result<(Self, Vec<worker::ScannedPage>), String> {
        let data = std::fs::read(&path).map_err(|e| e.to_string())?.into();
        let mut doc = Self {
            path,
            data,
            sizes: vec![],
        };
        let bytes = doc.process(None)?;
        let mut input = &bytes[..];
        let mut pages = vec![];
        while !input.is_empty() {
            let mut line = String::new();
            input.read_line(&mut line).map_err(|e| e.to_string())?;
            let mut fields = line.split_whitespace();
            let mut number = || {
                fields
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or("Invalid image header")
            };
            let dpi = number()? as u32;
            doc.sizes.push(number()?);
            let mut img = vec![0; number()? as usize];
            input.read_exact(&mut img).map_err(|e| e.to_string())?;
            pages.push(worker::prepare(img, dpi).map_err(|e| e.to_string())?);
        }
        if pages.is_empty() {
            return Err("No images found".into());
        }
        Ok((doc, pages))
    }

    pub fn process(&self, images: Option<&[Option<Arc<Encoded>>]>) -> Result<Vec<u8>, String> {
        let mut child =
            Command::new(std::env::var_os("PDF_REDUCE_PYTHON").unwrap_or_else(|| "python3".into()))
                .args([
                    "-I",
                    "-c",
                    include_str!("reduce.py"),
                    if images.is_some() { "write" } else { "read" },
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
        let sent = (|| -> std::io::Result<()> {
            let mut pipe = child.stdin.take().unwrap();
            writeln!(pipe, "{}", self.data.len())?;
            pipe.write_all(&self.data)?;
            for image in images.unwrap_or_default().iter().flatten() {
                writeln!(
                    pipe,
                    "{} {} {}",
                    image.width,
                    image.height,
                    image.jpeg.len()
                )?;
                pipe.write_all(&image.jpeg)?;
            }
            Ok(())
        })();
        let result = child.wait_with_output().map_err(|e| e.to_string())?;
        if !result.status.success() {
            return Err(format!(
                "PDF processing failed. {}",
                String::from_utf8_lossy(&result.stderr).trim()
            ));
        }
        sent.map_err(|e| e.to_string())?;
        Ok(result.stdout)
    }
}
