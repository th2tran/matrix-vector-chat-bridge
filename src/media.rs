use std::{
    io::{Cursor, Read},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use matrix_sdk::{
    Client, reqwest,
    ruma::events::room::{
        ImageInfo, MediaSource,
        message::{
            AudioInfo, AudioMessageEventContent, FileInfo, FileMessageEventContent, FormattedBody,
            ImageMessageEventContent, MessageType, RoomMessageEventContent, VideoInfo,
            VideoMessageEventContent,
        },
    },
};
use matrix_sdk_crypto::AttachmentDecryptor;

pub struct MatrixAttachment {
    pub name: String,
    pub mime_type: String,
    pub caption: Option<String>,
    pub formatted: Option<FormattedBody>,
    pub size: Option<u64>,
    pub source: MediaSource,
}

pub fn matrix_media_content(
    name: String,
    mime: &mime_guess::mime::Mime,
    size: usize,
    caption: String,
    formatted: Option<FormattedBody>,
    source: MediaSource,
) -> Result<RoomMessageEventContent> {
    let size = u64::try_from(size)?
        .try_into()
        .context("attachment size cannot be represented in Matrix")?;
    let msgtype = match mime.type_() {
        mime_guess::mime::IMAGE => {
            let mut info = ImageInfo::new();
            info.mimetype = Some(mime.to_string());
            info.size = Some(size);
            let mut content = ImageMessageEventContent::new(caption, source);
            content.formatted = formatted;
            content.filename = Some(name);
            content.info = Some(Box::new(info));
            MessageType::Image(content)
        }
        mime_guess::mime::VIDEO => {
            let mut info = VideoInfo::new();
            info.mimetype = Some(mime.to_string());
            info.size = Some(size);
            let mut content = VideoMessageEventContent::new(caption, source);
            content.formatted = formatted;
            content.filename = Some(name);
            content.info = Some(Box::new(info));
            MessageType::Video(content)
        }
        mime_guess::mime::AUDIO => {
            let mut info = AudioInfo::new();
            info.mimetype = Some(mime.to_string());
            info.size = Some(size);
            let mut content = AudioMessageEventContent::new(caption, source);
            content.formatted = formatted;
            content.filename = Some(name);
            content.info = Some(Box::new(info));
            MessageType::Audio(content)
        }
        _ => {
            let mut info = FileInfo::new();
            info.mimetype = Some(mime.to_string());
            info.size = Some(size);
            let mut content = FileMessageEventContent::new(caption, source);
            content.formatted = formatted;
            content.filename = Some(name);
            content.info = Some(Box::new(info));
            MessageType::File(content)
        }
    };
    Ok(RoomMessageEventContent::new(msgtype))
}

pub fn matrix_attachment(message: &MessageType) -> Option<MatrixAttachment> {
    macro_rules! attachment {
        ($content:expr) => {{
            let content = $content;
            Some(MatrixAttachment {
                name: content.filename().to_owned(),
                mime_type: content
                    .info
                    .as_ref()
                    .and_then(|i| i.mimetype.clone())
                    .unwrap_or_else(|| "application/octet-stream".into()),
                caption: content.caption().map(str::to_owned),
                formatted: content.formatted_caption().cloned(),
                size: content.info.as_ref().and_then(|i| i.size).map(u64::from),
                source: content.source.clone(),
            })
        }};
    }
    match message {
        MessageType::Image(content) => attachment!(content),
        MessageType::File(content) => attachment!(content),
        MessageType::Audio(content) => attachment!(content),
        MessageType::Video(content) => attachment!(content),
        _ => None,
    }
}

pub async fn download_matrix(
    client: &Client,
    attachment: &MatrixAttachment,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if attachment.size.is_some_and(|size| size > max_bytes as u64) {
        bail!("attachment exceeds the configured size limit");
    }

    let uri = match &attachment.source {
        MediaSource::Plain(uri) => uri,
        MediaSource::Encrypted(file) => &file.url,
    };
    let (server, media_id) = uri.parts().context("invalid Matrix media URI")?;
    let mut url = client.homeserver();
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid Matrix homeserver URL"))?
        .clear()
        .extend([
            "_matrix",
            "client",
            "v1",
            "media",
            "download",
            server.as_str(),
            media_id,
        ]);
    let token = client
        .matrix_auth()
        .session()
        .context("Matrix session unavailable")?
        .tokens
        .access_token;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .context("cannot initialize Matrix media client")?;
    let mut response = http
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .context("Matrix media download failed")?;
    if !response.status().is_success() {
        bail!("Matrix media download returned HTTP {}", response.status());
    }
    if response
        .content_length()
        .is_some_and(|size| size > max_bytes as u64)
    {
        bail!("attachment exceeds the configured size limit");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Matrix media download interrupted")?
    {
        if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
            bail!("attachment exceeds the configured size limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    if let MediaSource::Encrypted(file) = &attachment.source {
        let mut encrypted = Cursor::new(bytes);
        let mut decryptor = AttachmentDecryptor::new(&mut encrypted, file.as_ref().clone().into())
            .context("invalid Matrix attachment encryption metadata")?;
        let mut plaintext = Vec::new();
        decryptor
            .read_to_end(&mut plaintext)
            .context("could not decrypt Matrix attachment")?;
        Ok(plaintext)
    } else {
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::events::room::EncryptedFile;
    use matrix_sdk_crypto::AttachmentEncryptor;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    fn test_attachment(source: MediaSource) -> MatrixAttachment {
        MatrixAttachment {
            name: "test.txt".into(),
            mime_type: "text/plain".into(),
            caption: None,
            formatted: None,
            size: None,
            source,
        }
    }

    async fn test_server(response: Vec<u8>) -> (Client, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = Client::builder()
            .homeserver_url(format!("http://{address}"))
            .build()
            .await
            .unwrap();
        let session: matrix_sdk::authentication::matrix::MatrixSession =
            serde_json::from_value(serde_json::json!({
                "user_id":"@bridge:example.org", "device_id":"TEST", "access_token":"test-token"
            }))
            .unwrap();
        client.restore_session(session).await.unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let count = stream.read(&mut chunk).await.unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
            }
            stream.write_all(&response).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        (client, server)
    }

    fn response(body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    #[test]
    fn matrix_media_preserves_filename_caption_and_type() {
        for (mime, expected) in [
            ("image/png", "m.image"),
            ("video/mp4", "m.video"),
            ("audio/mpeg", "m.audio"),
            ("application/pdf", "m.file"),
        ] {
            let source = MediaSource::Plain("mxc://example.org/blob".try_into().unwrap());
            let content = matrix_media_content(
                "test".into(),
                &mime.parse().unwrap(),
                3,
                "caption".into(),
                Some(FormattedBody::html("<p><strong>caption</strong></p>")),
                source,
            )
            .unwrap();
            let json = serde_json::to_value(&content).unwrap();
            assert_eq!(json["msgtype"], expected);
            assert_eq!(json["body"], "caption");
            assert_eq!(json["formatted_body"], "<p><strong>caption</strong></p>");
            assert_eq!(json["filename"], "test");
            assert_eq!(json["info"]["size"], 3);
            let read = matrix_attachment(&content.msgtype).unwrap();
            assert_eq!(read.caption.as_deref(), Some("caption"));
            assert_eq!(read.size, Some(3));
        }
    }

    #[tokio::test]
    async fn matrix_download_is_authenticated_and_limits_actual_bytes() {
        let source = MediaSource::Plain("mxc://example.org/blob".try_into().unwrap());
        let (client, server) = test_server(response(b"abc")).await;
        assert_eq!(
            download_matrix(&client, &test_attachment(source.clone()), 3)
                .await
                .unwrap(),
            b"abc"
        );
        let request = server.await.unwrap().to_lowercase();
        assert!(request.contains("get /_matrix/client/v1/media/download/example.org/blob"));
        assert!(request.contains("authorization: bearer test-token"));

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nabcd\r\n0\r\n\r\n".to_vec();
        let (client, server) = test_server(chunked).await;
        assert!(
            download_matrix(&client, &test_attachment(source.clone()), 3)
                .await
                .is_err()
        );
        server.await.unwrap();

        let (client, server) = test_server(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/\r\nContent-Length: 0\r\n\r\n"
                .to_vec(),
        )
        .await;
        assert!(
            download_matrix(&client, &test_attachment(source), 3)
                .await
                .is_err()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn matrix_download_decrypts_and_checks_encrypted_files() {
        let mut plain = Cursor::new(b"private file".to_vec());
        let mut encryptor = AttachmentEncryptor::new(&mut plain);
        let mut encrypted = Vec::new();
        encryptor.read_to_end(&mut encrypted).unwrap();
        let info = encryptor.finish();
        let file = EncryptedFile::new(
            "mxc://example.org/blob".try_into().unwrap(),
            info.encryption_info,
            info.hashes,
        );
        let source = MediaSource::Encrypted(Box::new(file));
        let (client, server) = test_server(response(&encrypted)).await;
        assert_eq!(
            download_matrix(&client, &test_attachment(source.clone()), 20)
                .await
                .unwrap(),
            b"private file"
        );
        server.await.unwrap();
        encrypted[0] ^= 1;
        let (client, server) = test_server(response(&encrypted)).await;
        assert!(
            download_matrix(&client, &test_attachment(source), 20)
                .await
                .is_err()
        );
        server.await.unwrap();
    }
}
