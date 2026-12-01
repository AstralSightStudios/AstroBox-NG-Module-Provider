//! Read-only projection of the official `index_v2_ext.proto` schema. The CSV
//! supplies all authority fields; this decoder only keeps display overrides.
use std::collections::HashMap;

use anyhow::{bail, ensure};
use prost::Message;

use crate::community::models::official::IndexV2;

#[derive(Clone, PartialEq, Message)]
struct IndexExtension {
    #[prost(uint32, tag = "1")]
    schema_version: u32,
    #[prost(bytes = "vec", tag = "2")]
    source_csv_sha256: Vec<u8>,
    #[prost(message, repeated, tag = "3")]
    resources: Vec<Resource>,
}

#[derive(Clone, PartialEq, Message)]
struct Resource {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, tag = "4")]
    repo_owner: String,
    #[prost(string, tag = "5")]
    repo_name: String,
    #[prost(string, tag = "6")]
    repo_commit_hash: String,
    #[prost(message, repeated, tag = "13")]
    localizations: Vec<Localization>,
    #[prost(bool, tag = "14")]
    localization_checked: bool,
}

#[derive(Clone, PartialEq, Message)]
struct Localization {
    #[prost(string, tag = "1")]
    locale: String,
    #[prost(string, optional, tag = "2")]
    name: Option<String>,
    #[prost(string, optional, tag = "3")]
    description: Option<String>,
    #[prost(string, optional, tag = "4")]
    icon: Option<String>,
    #[prost(string, optional, tag = "5")]
    cover: Option<String>,
    #[prost(message, tag = "6")]
    preview: Option<PreviewList>,
}

#[derive(Clone, PartialEq, Message)]
struct PreviewList {
    #[prost(string, repeated, tag = "1")]
    paths: Vec<String>,
}

struct Translations {
    owner: String,
    repo: String,
    revision: String,
    by_locale: HashMap<String, Localization>,
}

#[derive(Default)]
pub(super) struct Index(HashMap<String, Translations>);

#[derive(Clone, Copy, Default)]
pub(super) struct Display<'a> {
    pub name: Option<&'a str>,
    pub description: Option<&'a str>,
    pub icon: Option<&'a str>,
    pub cover: Option<&'a str>,
    pub preview: Option<&'a [String]>,
}

fn safe_path(path: &str) -> bool {
    path.len() <= 512
        && path == path.trim()
        && !path.contains([':', '\\', '%', '?', '#'])
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn normalize_locale(locale: &str) -> Option<String> {
    if locale.len() > 63 {
        return None;
    }
    let mut parts = locale.split('-');
    let base = parts.next()?;
    if !(2..=8).contains(&base.len()) || !base.bytes().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    if !parts.all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|c| c.is_ascii_alphanumeric())) {
        return None;
    }
    Some(locale.to_ascii_lowercase())
}

pub(super) fn locale_chain(locale: &str) -> Vec<String> {
    let Some(tag) = normalize_locale(locale) else {
        return Vec::new();
    };
    let mut tags = Vec::new();
    let mut current = tag.as_str();
    loop {
        tags.push(current.to_owned());
        let Some((parent, _)) = current.rsplit_once('-') else {
            break;
        };
        if parent == "zh" {
            match current {
                "zh-hk" | "zh-mo" | "zh-tw" => tags.push("zh-hant".into()),
                "zh-cn" | "zh-sg" => tags.push("zh-hans".into()),
                _ => {}
            }
        }
        current = parent;
    }
    tags
}

pub(super) fn parse(bytes: &[u8]) -> anyhow::Result<Index> {
    let wire = IndexExtension::decode(bytes)?;
    ensure!(
        wire.schema_version == 1 && wire.source_csv_sha256.len() == 32,
        "invalid index extension version or digest"
    );
    ensure!(
        wire.resources.len() <= 20_000,
        "too many index extension rows"
    );
    let mut index = HashMap::new();
    for row in wire.resources {
        if !row.localization_checked || row.localizations.is_empty() {
            continue;
        }
        ensure!(
            row.localizations.len() <= 32,
            "too many locales for a resource"
        );
        let mut by_locale = HashMap::new();
        for mut translation in row.localizations {
            let Some(key) = normalize_locale(&translation.locale) else {
                continue;
            };
            translation.name = translation
                .name
                .filter(|s| !s.trim().is_empty() && s.len() <= 512);
            translation.description = translation
                .description
                .filter(|s| !s.trim().is_empty() && s.len() <= 16_384);
            translation.icon = translation.icon.filter(|s| safe_path(s));
            translation.cover = translation.cover.filter(|s| safe_path(s));
            translation.preview = translation
                .preview
                .filter(|p| p.paths.len() <= 16 && p.paths.iter().all(|s| safe_path(s)));
            if by_locale.insert(key, translation).is_some() {
                bail!("duplicate locale in index extension");
            }
        }
        if index
            .insert(
                row.id,
                Translations {
                    owner: row.repo_owner,
                    repo: row.repo_name,
                    revision: row.repo_commit_hash,
                    by_locale,
                },
            )
            .is_some()
        {
            bail!("duplicate resource ID in index extension");
        }
    }
    Ok(Index(index))
}

impl Index {
    pub(super) fn display<'a>(&'a self, item: &IndexV2, locales: &[String]) -> Display<'a> {
        let Some(row) = self.0.get(&item.id).filter(|row| {
            row.owner.eq_ignore_ascii_case(&item.repo_owner)
                && row.repo.eq_ignore_ascii_case(&item.repo_name)
                && row.revision.eq_ignore_ascii_case(&item.repo_commit_hash)
        }) else {
            return Display::default();
        };
        let mut display = Display::default();
        for locale in locales {
            let Some(t) = row.by_locale.get(locale) else {
                continue;
            };
            display.name = display.name.or(t.name.as_deref());
            display.description = display.description.or(t.description.as_deref());
            display.icon = display.icon.or(t.icon.as_deref());
            display.cover = display.cover.or(t.cover.as_deref());
            display.preview = display
                .preview
                .or(t.preview.as_ref().map(|p| p.paths.as_slice()));
        }
        display
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::community::officialv2::network::parse_index;
    use base64::Engine as _;

    #[test]
    fn every_app_language_tag_resolves_to_the_expected_translation() {
        // 标签与 web/src/i18n/core.ts 的 getLangTag 对 16 种界面语言的输出一致。
        let csv = b"id,name,restype,repo_owner,repo_name,repo_commit_hash,icon,cover,tags,device_vendors,devices,paid_type\nrid,Raw,watchface,owner,repo,123abcd,icon.png,cover.png,,xiaomi,xmb10,\n";
        let item = parse_index(csv).unwrap().pop().unwrap();
        let wire = IndexExtension {
            schema_version: 1,
            source_csv_sha256: vec![0; 32],
            resources: vec![Resource {
                id: "rid".into(),
                repo_owner: "owner".into(),
                repo_name: "repo".into(),
                repo_commit_hash: "123abcd".into(),
                localization_checked: true,
                localizations: vec![
                    Localization {
                        locale: "en".into(),
                        name: Some("English".into()),
                        ..Default::default()
                    },
                    Localization {
                        locale: "zh-Hant".into(),
                        name: Some("繁體".into()),
                        ..Default::default()
                    },
                ],
            }],
        };
        let index = parse(&wire.encode_to_vec()).unwrap();
        let expected = [
            ("zh-CN", None),
            ("zh-HK", Some("繁體")),
            ("zh-TW", Some("繁體")),
            ("en-US", Some("English")),
            ("ja", None),
            ("lzh", None),
            ("hi", None),
            ("pt-BR", None),
            ("ru", None),
            ("ko-KR", None),
            ("fr-FR", None),
            ("de-DE", None),
            ("es-ES", None),
            ("it-IT", None),
            ("zh", None),
            ("zh-Meme", None),
        ];
        for (tag, name) in expected {
            let display = index.display(&item, &locale_chain(tag));
            assert_eq!(display.name, name, "app language tag {tag}");
        }
    }

    #[test]
    fn reads_the_catalog_builders_full_protobuf_row() {
        // Generated by build_index_v2_ext.py with the canonical .proto. Includes
        // the default CSV fields the Rust projection intentionally ignores.
        let bytes = base64::engine::general_purpose::STANDARD.decode(concat!(
            "CAESIPNllhnNdN7fEHQMnpC8284D6RaAX5oES/lu1ryywlbXGosBCgNyaWQSC0RlZmF1bHQgcmlk",
            "Ggl3YXRjaGZhY2UiBW93bmVyKgNyaWQyBzEyM2FiY2Q6CGljb24ucG5nQgljb3Zlci5wbmdKA3RhZ",
            "1IGeGlhb21pWgV4bWIxMGosCgJlbhIJTG9jYWxpemVkGgZEZXRhaWwqEWFzc2V0cy9jb3Zlci53ZWJwMgBwAQ==",
        )).unwrap();
        let catalog = parse_index(b"id,name,restype,repo_owner,repo_name,repo_commit_hash,icon,cover,tags,device_vendors,devices,paid_type\nrid,Raw,watchface,owner,rid,123abcd,icon.png,cover.png,,xiaomi,xmb10,\n").unwrap();
        let overlay = parse(&bytes).unwrap();
        let display = overlay.display(&catalog[0], &locale_chain("en-US"));
        assert_eq!(display.name, Some("Localized"));
        assert_eq!(display.description, Some("Detail"));
        assert_eq!(display.cover, Some("assets/cover.webp"));
        assert_eq!(display.preview, Some(&[][..]));
    }

    #[test]
    fn overlays_fields_per_locale_and_never_uses_another_revision() {
        let csv = b"id,name,restype,repo_owner,repo_name,repo_commit_hash,icon,cover,tags,device_vendors,devices,paid_type\nrid,Raw,watchface,owner,repo,123abcd,icon.png,cover.png,,xiaomi,xmb10,\n";
        let mut item = parse_index(csv).unwrap().pop().unwrap();
        let wire = IndexExtension {
            schema_version: 1,
            source_csv_sha256: vec![0; 32],
            resources: vec![Resource {
                id: "rid".into(),
                repo_owner: "owner".into(),
                repo_name: "repo".into(),
                repo_commit_hash: "123abcd".into(),
                localization_checked: true,
                localizations: vec![
                    Localization {
                        locale: "zh-HK".into(),
                        name: Some("地區".into()),
                        preview: Some(PreviewList { paths: vec![] }),
                        ..Default::default()
                    },
                    Localization {
                        locale: "zh-Hant".into(),
                        name: Some("繁體".into()),
                        cover: Some("assets/zh/cover.webp".into()),
                        icon: Some("assets/%2e%2e/icon.webp".into()),
                        preview: Some(PreviewList {
                            paths: vec!["preview.webp".into()],
                        }),
                        ..Default::default()
                    },
                ],
            }],
        };
        let index = parse(&wire.encode_to_vec()).unwrap();
        let chain = locale_chain("zh-HK");
        let display = index.display(&item, &chain);
        assert_eq!(display.name, Some("地區"));
        assert_eq!(display.cover, Some("assets/zh/cover.webp"));
        assert_eq!(display.icon, None);
        assert_eq!(display.preview, Some(&[][..]));
        item.repo_commit_hash = "123abce".into();
        assert_eq!(index.display(&item, &chain).name, None);
    }
}
