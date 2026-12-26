use super::*;

pub fn unlock_pubsec_with_kek(
    file: &torcular_syntax::PdfFile,
    kek: &[u8],
) -> Result<Vec<u8>, String> {
    unlock_pubsec_with_kek_id(file, kek, None)
}

pub fn unlock_pubsec_with_kek_id(
    file: &torcular_syntax::PdfFile,
    kek: &[u8],
    kek_id: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    unlock_pubsec_with_blobs(
        file,
        |cms| unwrap_enveloped_with_kek_id(cms, kek, kek_id),
        if kek_id.is_some() {
            "no /Recipients entry matches the supplied KEK identifier"
        } else {
            "no /Recipients entry matches the supplied KEK"
        },
    )
}

pub fn unlock_pubsec_with_password_recipient(
    file: &torcular_syntax::PdfFile,
    password: &str,
) -> Result<Vec<u8>, String> {
    unlock_pubsec_with_blobs(
        file,
        |cms| unwrap_enveloped_with_password_recipient(cms, password),
        "no /Recipients entry matches the supplied recipient password",
    )
}

pub fn unwrap_enveloped_with_kek(cms: &[u8], kek: &[u8]) -> Result<EnvelopedContent, String> {
    unwrap_enveloped_with_kek_id(cms, kek, None)
}

pub fn unwrap_enveloped_with_kek_id(
    cms: &[u8],
    kek: &[u8],
    kek_id: Option<&[u8]>,
) -> Result<EnvelopedContent, String> {
    let enveloped = parse_enveloped_cms(cms)?;
    let key = unwrap_kekri_recipients(&enveloped, kek, kek_id)?;
    enveloped_content(&enveloped, key)
}

pub fn unwrap_enveloped_with_password_recipient(
    cms: &[u8],
    password: &str,
) -> Result<EnvelopedContent, String> {
    let enveloped = parse_enveloped_cms(cms)?;
    let key = unwrap_pwri_recipients(&enveloped, password)?;
    enveloped_content(&enveloped, key)
}

fn parse_enveloped_cms(cms: &[u8]) -> Result<EnvelopedData, String> {
    let info = parse_content_info(cms)?;
    if info.content_type.to_string() != ID_ENVELOPED_DATA {
        return Err(format!("CMS content type {}", info.content_type));
    }
    parse_enveloped_data(&info.content)
}

pub(super) fn unlock_pubsec_with_blobs<F>(
    file: &torcular_syntax::PdfFile,
    mut unwrap_blob: F,
    no_match_error: &str,
) -> Result<Vec<u8>, String>
where
    F: FnMut(&[u8]) -> Result<EnvelopedContent, String>,
{
    let blobs = file
        .pubsec_recipients()
        .map_err(|error| error.to_string())?;
    if blobs.is_empty() {
        return Err("Adobe.PubSec document has no /Recipients entries".to_string());
    }
    let mut matched_errors = Vec::new();
    for blob in blobs {
        let content = match unwrap_blob(&blob) {
            Ok(content) => content,
            Err(error) if error.starts_with("no recipientInfo matches") => continue,
            Err(error) => {
                matched_errors.push(error);
                continue;
            }
        };
        return match content.decrypt_payload()? {
            Some(key) => Ok(key),
            None => Ok(content.key),
        };
    }
    if let Some(error) = matched_errors.into_iter().next() {
        return Err(error);
    }
    Err(no_match_error.to_string())
}

fn unwrap_kekri_recipients(
    enveloped: &EnvelopedData,
    kek: &[u8],
    kek_id: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mut had_kekri = false;
    let mut first_error = None;
    for recipient in enveloped.recip_infos.0.iter() {
        let RecipientInfo::Kekri(info) = recipient else {
            continue;
        };
        had_kekri = true;
        if let Some(expected) = kek_id {
            if info.kek_id.kek_identifier.as_bytes() != expected {
                continue;
            }
        }
        match cms_extra::unwrap_kek_recipient(info, kek) {
            Ok(key) => return Ok(key),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    if had_kekri {
        Err("no recipientInfo matches the supplied KEK identifier".to_string())
    } else {
        Err("no recipientInfo matches the supplied KEK".to_string())
    }
}

fn unwrap_pwri_recipients(enveloped: &EnvelopedData, password: &str) -> Result<Vec<u8>, String> {
    let mut first_error = None;
    for recipient in enveloped.recip_infos.0.iter() {
        let RecipientInfo::Pwri(info) = recipient else {
            continue;
        };
        match cms_extra::unwrap_password_recipient(info, password) {
            Ok(key) => return Ok(key),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Err("no recipientInfo matches the supplied recipient password".to_string())
}
