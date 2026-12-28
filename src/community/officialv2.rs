mod flight;
mod localization;
mod network;
mod res_pack;

use flight::Flights;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    cdn::GitHubCdn,
    community::{
        CancellationToken, CommunityProvider,
        models::{
            common::{
                CanopusDeviceCompat, ManifestDownloadV2, ManifestItemV2, ManifestV2, PaidTypeV2,
                ProgressData,
                ProviderState, ResourceTypeV2, SearchConfig, SortRuleV2,
            },
            official::{DeviceMapV2, DeviceV2, IndexV2},
        },
    },
};
use account::AccountStore;
use anyhow::{Context, anyhow};
use arc_swap::ArcSwap;
use base64::Engine as _;
use async_trait::async_trait;
use futures_util::StreamExt;
use ib_pinyin::{matcher::PinyinMatcher, pinyin::PinyinNotation};
use memchr::memmem::Finder;
use rand::seq::SliceRandom;
use regex::Regex;
use hostio::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

const HIDE_PAID: &str = "hide_paid"; // 隐藏付费
const HIDE_FORCE_PAID: &str = "hide_force_paid"; // 隐藏强制付费
const QUICK_APP: &str = "quick_app"; // 快应用
const WATCHFACE: &str = "watchface"; // 表盘
const CANOPUS: &str = "canopus"; // 模块
const OTHER: &str = "other";
const RES_PACK: &str = "res_pack"; // 资源包
const SERIES: &str = "series"; // 作品系列 / 合集
// 展示覆盖层（index_v2_ext.pb）所在的分支和刷新时的预算。
const LOCALIZATION_REPO_REF: &str = "refs/heads/index-v2-ext";
const LOCALIZATION_BUDGET: Duration = Duration::from_secs(10);
const ACCOUNT_SOURCE_STORAGE_KEY: &str = "network_account_source_cfg";
const ASTROBOX_ACCOUNT_PROVIDER: &str = "astrobox";

// 选中官方镜像源时，图片经境内 CDN 取回后内联为 base64 data URI（绕开 webview 直连 GitHub）
const MAX_INLINE_IMAGE_BYTES: usize = 4 * 1024 * 1024; // 单张内联上限，超过则回退原始 URL
const IMAGE_B64_CACHE_CAP: usize = 1024; // 内存缓存条数上限；内容按 commit 寻址、不可变
const IMAGE_INLINE_CONCURRENCY: usize = 12; // 单页内联的并发抓取数
const GITHUB_TOKEN_RETRY_COOLDOWN: Duration = Duration::from_secs(600); // 取 GitHub token 暂时失败后的冷却时间
const GITHUB_TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(10); // 取 GitHub token 的请求超时，避免单飞时久等

// 当前 AstroBox 账号的 GitHub access_token 状态，整个应用生命周期内有效
#[derive(Debug, Clone, PartialEq)]
enum GithubTokenState {
    // 拿到了 token，后续请求直接复用
    Ready(String),
    // 确定拿不到（未绑定 / 401 / 403 / GitHub 判定 token 失效），本次生命周期不再请求
    Unavailable,
    // 暂时失败（网络错误 / 5xx / 429），冷却到该时刻前直接走 raw
    CoolingDown(Instant),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountSourceConfig {
    source: Option<AccountSourceId>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum AccountSourceId {
    CasAstralsight,
    WaterFlames,
}

impl Default for AccountSourceId {
    fn default() -> Self {
        Self::CasAstralsight
    }
}

impl AccountSourceId {
    fn astrobox_api_base_url(self) -> &'static str {
        match self {
            Self::CasAstralsight => "https://astrobox-api.astralsight.space",
            Self::WaterFlames => "https://asastrobox-api.waterflames.cn",
        }
    }
}

#[derive(Debug, Serialize)]
struct SourceCdnDownloadRequest {
    id: String,
    device: Option<String>,
    node: &'static str,
}

#[derive(Debug, Deserialize)]
struct SourceCdnDownloadResponse {
    url: String,
    accelerated: bool,
    #[allow(dead_code)]
    #[serde(rename = "expiresAt")]
    expires_at: Option<u64>,
    #[allow(dead_code)]
    node: Option<String>,
}

#[derive(Debug, Serialize)]
struct SourceCdnImagesItem {
    id: String,
    paths: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SourceCdnImagesRequest {
    items: Vec<SourceCdnImagesItem>,
    node: &'static str,
}

#[derive(Debug, Deserialize)]
struct SourceCdnImageEntry {
    path: String,
    url: String,
    accelerated: bool,
}

#[derive(Debug, Deserialize)]
struct SourceCdnImagesResultItem {
    id: String,
    images: Vec<SourceCdnImageEntry>,
}

#[derive(Debug, Deserialize)]
struct SourceCdnImagesResponse {
    results: Vec<SourceCdnImagesResultItem>,
}

// 一次图片内联请求：定位某资源仓内某相对图片
struct ImageRef {
    id: String,
    owner: String,
    repo: String,
    commit: String,
    rel: String, // 规范化的仓内相对路径(无前导 /)
}

// content-type 缺失时按 URL 扩展名兜底推断图片 MIME
fn guess_image_mime(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg"
    } else if path.ends_with(".webp") {
        "image/webp"
    } else if path.ends_with(".gif") {
        "image/gif"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".bmp") {
        "image/bmp"
    } else if path.ends_with(".avif") {
        "image/avif"
    } else {
        "image/png"
    }
}

const COMMUNITY_REPO_OWNER: &str = "AstralSightStudios";
const COMMUNITY_REPO_NAME: &str = "AstroBox-Repo";
const COMMUNITY_REPO_COMMIT: &str = "refs/heads/main";
const COMMUNITY_REPO_INLINE_ID: &str = "__astrobox_community__";

/// 构造社区仓 blogs 目录下的 raw URL（用于相对路径）。
fn build_community_blogs_raw_url(rel: &str) -> String {
    format!(
        "https://raw.githubusercontent.com/{}/{}/{}/blogs/{}",
        COMMUNITY_REPO_OWNER,
        COMMUNITY_REPO_NAME,
        COMMUNITY_REPO_COMMIT,
        rel.trim_start_matches('/')
    )
}

/// 判断 URL 是否属于当前社区 raw 源，并返回仓内相对路径。
fn parse_community_repo_raw_url(url: &str) -> Option<String> {
    let prefix = format!(
        "https://raw.githubusercontent.com/{}/{}/{}/",
        COMMUNITY_REPO_OWNER, COMMUNITY_REPO_NAME, COMMUNITY_REPO_COMMIT
    );
    url.strip_prefix(&prefix).map(|s| s.to_string())
}

/// 判断字符串是否为绝对 URL（含协议或 // 开头）。
fn is_absolute_url(value: &str) -> bool {
    static ABSOLUTE_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:[a-zA-Z][a-zA-Z0-9+.\-]*:|//)").unwrap()
    });
    ABSOLUTE_RE.is_match(value.trim())
}

/// 把探索页资源字段解析为可直接按 CDN 改写的 raw URL。
fn resolve_explore_v2p1_asset_url(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return trimmed.to_owned();
    }
    if is_absolute_url(trimmed) {
        trimmed.to_owned()
    } else {
        build_community_blogs_raw_url(trimmed)
    }
}

/// 移除 JSONC 中的行注释与块注释，保留字符串字面量内容。
fn strip_jsonc_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut in_block = false;
    let mut escape = false;

    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if in_block {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'/') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\n' {
                    out.push('\n');
                    break;
                }
            }
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            in_block = true;
            continue;
        }
        out.push(ch);
    }
    out
}

/// 移除 JSON 中数组/对象末尾的多余逗号，保留字符串内的逗号。
fn strip_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escape = false;

    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        if ch == ',' {
            let mut found_closer = false;
            let mut cloned = chars.clone();
            while let Some(&c) = cloned.peek() {
                if c.is_whitespace() {
                    cloned.next();
                } else if c == ']' || c == '}' {
                    found_closer = true;
                    break;
                } else {
                    break;
                }
            }
            if found_closer {
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        chars.next();
                    } else {
                        break;
                    }
                }
                continue;
            }
        }
        out.push(ch);
    }
    out
}

fn parse_jsonc(input: &str) -> anyhow::Result<serde_json::Value> {
    let text = strip_jsonc_comments(input);
    let text = strip_trailing_commas(&text);
    serde_json::from_str(&text).context("failed to parse JSONC as JSON")
}

#[derive(Clone)]
enum PathSegment {
    Key(String),
    Index(usize),
}

struct ExploreAssetRef {
    path: Vec<PathSegment>,
    raw_url: String,
}

fn set_value_at_path(value: &mut serde_json::Value, path: &[PathSegment], new_value: serde_json::Value) {
    let mut current = value;
    if path.is_empty() {
        return;
    }
    for seg in &path[..path.len() - 1] {
        match seg {
            PathSegment::Key(k) => current = current.get_mut(k.as_str()).unwrap(),
            PathSegment::Index(i) => current = current.get_mut(*i).unwrap(),
        }
    }
    match &path[path.len() - 1] {
        PathSegment::Key(k) => current[k.as_str()] = new_value,
        PathSegment::Index(i) => current[*i] = new_value,
    }
}

fn collect_explore_v2p1_assets(value: &serde_json::Value, path: &mut Vec<PathSegment>, out: &mut Vec<ExploreAssetRef>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if (k == "backgroundImg" || k == "avatarUrl") && v.is_string() {
                    if let Some(s) = v.as_str() {
                        let raw_url = resolve_explore_v2p1_asset_url(s);
                        let mut asset_path = path.clone();
                        asset_path.push(PathSegment::Key(k.clone()));
                        out.push(ExploreAssetRef { path: asset_path, raw_url });
                    }
                }
                path.push(PathSegment::Key(k.clone()));
                collect_explore_v2p1_assets(v, path, out);
                path.pop();
            }
        }
        serde_json::Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                path.push(PathSegment::Index(i));
                collect_explore_v2p1_assets(v, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

struct Catalog {
    index: Arc<Vec<IndexV2>>,
    device_map: Arc<DeviceMapV2>,
    // 来自 index_v2_ext.pb 的展示覆盖层。和 CSV 在同一次刷新里取回、同一次发布，
    // 查询时只读它，绝不在查询路径上联网。
    localization: Arc<localization::Index>,
}

struct ExploreState {
    value: Arc<serde_json::Value>,
    error: Option<String>,
}

fn publish_refresh(
    catalog: &ArcSwap<Catalog>,
    explore_state: &ArcSwap<ExploreState>,
    index: anyhow::Result<Vec<IndexV2>>,
    devices: anyhow::Result<DeviceMapV2>,
    explore: anyhow::Result<serde_json::Value>,
    localization: Option<localization::Index>,
) -> anyhow::Result<()> {
    match explore {
        Ok(value) => explore_state.store(Arc::new(ExploreState {
            value: Arc::new(value),
            error: None,
        })),
        // 与目录一致：刷新失败不把本次运行中已加载的探索内容覆盖成错误。
        Err(error) if explore_state.load().value.is_null() => {
            explore_state.store(Arc::new(ExploreState {
                value: Arc::new(serde_json::Value::Null),
                error: Some(format!("{error:#}")),
            }))
        }
        Err(error) => {
            log::warn!("[OfficialV2] explore refresh failed, keeping loaded payload: {error:#}")
        }
    }
    // 覆盖层是可选的：这次没取到就沿用上一份。每次使用时仍会核对资源 ID、仓库和提交，
    // 所以旧覆盖层最多是少显示，不会把别的版本的素材套到新版本上。
    let localization = match localization {
        Some(fresh) => Arc::new(fresh),
        None => Arc::clone(&catalog.load().localization),
    };
    let next = Catalog {
        index: Arc::new(index?),
        device_map: Arc::new(devices?),
        localization,
    };
    catalog.store(Arc::new(next));
    Ok(())
}

pub fn validate_index_bytes(bytes: &[u8]) -> anyhow::Result<()> {
    network::parse_index(bytes).map(|_| ())
}

pub struct OfficialV2Provider {
    sandbox_user: Option<String>,
    cdn: ArcSwap<GitHubCdn>,
    catalog: ArcSwap<Catalog>,
    explore: ArcSwap<ExploreState>,
    refresh_flights: Flights<()>,
    refresh_lock: AsyncMutex<()>,
    manifest_flights: Flights<ManifestV2>,
    network: network::Network,
    // Optional metadata has separate route health: a missing rollout artifact
    // must not penalize any of the CSV/manifest routes.
    localization_network: network::Network,
    state: ArcSwap<ProviderState>,
    // 图片 base64 内联缓存：cosKey -> data URI（commit 寻址、不可变）
    image_b64_cache: Mutex<HashMap<String, Arc<str>>>,
    // manifest_v2.json 内存缓存：owner/name@commit -> ManifestV2（commit 寻址、不可变）
    manifest_cache: Mutex<HashMap<String, ManifestV2>>,
    // Raw CDN 在本次生命周期内是否撞过 GitHub 限流；撞过之后有 token 就直接走 API
    raw_rate_limited: AtomicBool,
    // (AstroBox token, GitHub token 状态)。用 AstroBox token 作键，切换账号后重新判断；
    // 异步锁在取 token 期间一直持有，并发请求只会发出一次 /auth/api/github-token。
    github_token_state: AsyncMutex<Option<(String, GithubTokenState)>>,
}

impl OfficialV2Provider {
    pub fn new(cdn: GitHubCdn) -> Self {
        Self {
            sandbox_user: None,
            cdn: ArcSwap::new(Arc::new(cdn)),
            catalog: ArcSwap::from_pointee(Catalog {
                index: Arc::new(Vec::new()),
                device_map: Arc::new(DeviceMapV2::default()),
                localization: Arc::new(localization::Index::default()),
            }),
            explore: ArcSwap::from_pointee(ExploreState {
                value: Arc::new(serde_json::Value::Null),
                error: None,
            }),
            refresh_flights: Flights::default(),
            refresh_lock: AsyncMutex::new(()),
            manifest_flights: Flights::default(),
            network: network::Network::default(),
            localization_network: network::Network::default(),
            state: ArcSwap::new(Arc::new(ProviderState::Updating)),
            image_b64_cache: Mutex::new(HashMap::new()),
            manifest_cache: Mutex::new(HashMap::new()),
            raw_rate_limited: AtomicBool::new(false),
            github_token_state: AsyncMutex::new(None),
        }
    }

    pub fn sandbox(user: String) -> Self {
        Self { sandbox_user: Some(user), ..Self::new(GitHubCdn::Raw) }
    }

    async fn refresh_sandbox(&self, user: &str) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Snapshot {
            csv: String,
            devices: serde_json::Value,
            explore: serde_json::Value,
        }
        let base = self.current_account_source().await.astrobox_api_base_url();
        let response = hostio::http::Client::builder()
            .redirect(hostio::http::redirect::Policy::none())
            .build()?
            .get(format!("{base}/sandbox/official-v2/catalog"))
            .header("X-ASTROBOX-TOKEN", self.current_astrobox_token().await?)
            .header("X-ASTROBOX-SANDBOX-USER", urlencoding::encode(user).as_ref())
            .timeout(Duration::from_secs(15))
            .send().await?;
        if !response.status().is_success() {
            anyhow::bail!("OfficialV2 sandbox unavailable: {}", response.status());
        }
        let data: Snapshot = response.json().await?;
        let index = network::parse_sandbox_index(data.csv.as_bytes())?;
        let devices = network::parse_devices(&serde_json::to_vec(&data.devices)?)?;
        let explore = network::parse_explore(&serde_json::to_vec(&data.explore)?)?;
        publish_refresh(&self.catalog, &self.explore, Ok(index), Ok(devices), Ok(explore), None)
    }

    pub fn set_cdn(&self, cdn: GitHubCdn) {
        self.cdn.store(Arc::new(cdn));
    }

    async fn cache_root(&self) -> anyhow::Result<PathBuf> {
        let base = hostio::path::app_cache_dir()
            .await
            .map_err(|err| anyhow!("app cache directory unavailable: {err}"))?;
        Ok(PathBuf::from(base).join("community").join(if self.sandbox_user.is_some() { "sandbox_v2" } else { "official_v2" }))
    }

    pub fn device_map(&self) -> Arc<DeviceMapV2> {
        self.catalog.load().device_map.clone()
    }

    pub fn device_map_all(&self) -> Vec<DeviceV2> {
        let mut all: Vec<DeviceV2> = (*self.device_map())
            .clone()
            .xiaomi
            .values()
            .cloned()
            .collect();
        all.append(
            &mut (*self.device_map())
                .clone()
                .vivo
                .values()
                .cloned()
                .collect(),
        );

        all
    }

    pub fn explore(&self) -> anyhow::Result<Arc<serde_json::Value>> {
        let state = self.explore.load();
        if let Some(error) = &state.error {
            return Err(anyhow!("{error}"));
        }
        Ok(state.value.clone())
    }

    /// 把 explore_v2p1.jsonc 解析后的 payload 里所有图片 URL 按当前 CDN 改写。
    /// 当选中 AstroBox Pro 源 CDN 时，社区仓图片会经 `/source-cdn/images`
    /// 签成直链并内联为 base64 data URI，行为与全部资源页/详情页保持一致。
    async fn normalize_explore_v2p1_payload(&self, value: &mut serde_json::Value) -> anyhow::Result<()> {
        let cdn = *self.cdn.load_full();
        let mut refs = Vec::new();
        collect_explore_v2p1_assets(value, &mut Vec::new(), &mut refs);

        let inline_refs: Vec<ImageRef> = if cdn.uses_astrobox_source_cdn() {
            refs.iter()
                .filter(|r| parse_community_repo_raw_url(&r.raw_url).is_some())
                .map(|r| {
                    let rel = parse_community_repo_raw_url(&r.raw_url).unwrap();
                    ImageRef {
                        id: COMMUNITY_REPO_INLINE_ID.to_string(),
                        owner: COMMUNITY_REPO_OWNER.to_string(),
                        repo: COMMUNITY_REPO_NAME.to_string(),
                        commit: COMMUNITY_REPO_COMMIT.to_string(),
                        rel,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        let inlined = if inline_refs.is_empty() {
            HashMap::new()
        } else {
            self.inline_images(inline_refs).await
        };

        for r in refs {
            let new_url = if let Some(rel) = parse_community_repo_raw_url(&r.raw_url) {
                let key = Self::image_cos_key(
                    COMMUNITY_REPO_OWNER,
                    COMMUNITY_REPO_NAME,
                    COMMUNITY_REPO_COMMIT,
                    &rel,
                );
                if let Some(data_uri) = inlined.get(&key) {
                    data_uri.clone()
                } else {
                    cdn.convert_asset_url(&r.raw_url)
                }
            } else {
                cdn.convert_asset_url(&r.raw_url)
            };
            set_value_at_path(value, &r.path, serde_json::Value::String(new_url));
        }
        Ok(())
    }

    pub fn device_map_id_to_name(&self, id: &str) -> Option<String> {
        for dev in self.device_map_all() {
            if dev.id == id {
                return Some(dev.name.clone());
            }
        }
        None
    }

    pub fn device_map_name_to_id(&self, name: &str) -> Option<String> {
        for dev in self.device_map_all() {
            if dev.name == name {
                return Some(dev.id.clone());
            }
        }
        None
    }

    pub fn device_map_model_to_id(&self, model: &str) -> Option<String> {
        let device_map = self.catalog.load().device_map.clone();
        if let Some(device) = device_map.xiaomi.get(model) {
            return Some(device.id.clone());
        }
        if let Some(device) = device_map.vivo.get(model) {
            return Some(device.id.clone());
        }
        None
    }

    pub fn build_repo_raw_url(&self, owner: &str, name: &str, commit_hash: &str) -> String {
        format!(
            "https://raw.githubusercontent.com/{}/{}/{}",
            owner, name, commit_hash
        )
    }

    pub fn build_repo_cdn_url(&self, owner: &str, name: &str, commit_hash: &str) -> String {
        let cdn = *self.cdn.load_full();
        cdn.convert_url(&self.build_repo_raw_url(owner, name, commit_hash))
    }

    pub fn build_repo_cdn_url_by_index_item(&self, item: &IndexV2) -> String {
        self.build_repo_cdn_url(
            &item.repo_owner.clone(),
            &item.repo_name.clone(),
            &item.repo_commit_hash.clone(),
        )
    }

    /// 构造「返回给前端展示的图片」base：与 [`build_repo_cdn_url`] 类似，但在「GitHub DoH」下
    /// 走 `astrobox-ghdoh` 协议前缀，使前端原生 `<img>` 经 DoH 客户端回源。
    pub fn build_repo_asset_url(&self, owner: &str, name: &str, commit_hash: &str) -> String {
        let cdn = *self.cdn.load_full();
        cdn.convert_asset_url(&self.build_repo_raw_url(owner, name, commit_hash))
    }

    pub fn build_repo_asset_url_by_index_item(&self, item: &IndexV2) -> String {
        self.build_repo_asset_url(
            &item.repo_owner,
            &item.repo_name,
            &item.repo_commit_hash,
        )
    }

    fn resolve_repo_asset_url(&self, base: &str, path: &str) -> String {
        if path.starts_with("http://")
            || path.starts_with("https://")
            || path.starts_with("data:")
            || path.starts_with("blob:")
            || path.starts_with("tauri:")
            || path.starts_with('/')
        {
            return path.to_string();
        }
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    async fn current_account_source(&self) -> AccountSourceId {
        account::local_storage_get_json::<AccountSourceConfig>(ACCOUNT_SOURCE_STORAGE_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|cfg| cfg.source)
        .unwrap_or_default()
    }

    async fn current_astrobox_token(&self) -> anyhow::Result<String> {
        let account = AccountStore::new(ASTROBOX_ACCOUNT_PROVIDER)
            .load()
            .await
            .context("failed to read AstroBox account")?
            .ok_or_else(|| anyhow!("请先登录 AstroBox 账号"))?;
        account
            .token
            .filter(|token| !token.trim().is_empty())
            .ok_or_else(|| anyhow!("请先登录 AstroBox 账号"))
    }

    // 取当前账号的 GitHub access_token。只在 Raw CDN 真的撞了限流之后才会走到这里。
    // 未登录、或本地账号资料显示没绑定 GitHub 时直接返回 None，不发请求；
    // 结果按 AstroBox token 缓存整个应用生命周期，锁跨 await 持有实现单飞。
    async fn current_github_token(&self) -> Option<String> {
        let account = match AccountStore::new(ASTROBOX_ACCOUNT_PROVIDER)
            .load()
            .await
        {
            Ok(Some(account)) => account,
            Ok(None) => return None,
            Err(err) => {
                log::debug!("[OfficialV2] skip github token: failed to read AstroBox account: {err}");
                return None;
            }
        };
        let astrobox_token = account
            .token
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty())?
            .to_string();

        // getUserInfo 同步下来的 github 字段为空即未绑定；字段缺失时无法判断，交给接口确认
        if account
            .extra_as::<String>("github")
            .is_some_and(|github| github.trim().is_empty())
        {
            return None;
        }

        let mut state = self.github_token_state.lock().await;
        if let Some((key, cached)) = state.as_ref() {
            if key == &astrobox_token {
                match cached {
                    GithubTokenState::Ready(token) => return Some(token.clone()),
                    GithubTokenState::Unavailable => return None,
                    GithubTokenState::CoolingDown(until) if Instant::now() < *until => {
                        return None;
                    }
                    GithubTokenState::CoolingDown(_) => {}
                }
            }
        }

        let fetched = self.fetch_github_token(&astrobox_token).await;
        let token = match &fetched {
            GithubTokenState::Ready(token) => Some(token.clone()),
            _ => None,
        };
        *state = Some((astrobox_token, fetched));
        token
    }

    async fn fetch_github_token(&self, astrobox_token: &str) -> GithubTokenState {
        let cool_down = || GithubTokenState::CoolingDown(Instant::now() + GITHUB_TOKEN_RETRY_COOLDOWN);

        let base_url = self.current_account_source().await.astrobox_api_base_url();
        let response = match crate::net::default_client()
            .get(format!("{base_url}/auth/api/github-token"))
            .header("X-ASTROBOX-TOKEN", astrobox_token)
            .timeout(GITHUB_TOKEN_REQUEST_TIMEOUT)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                log::warn!("[OfficialV2] github token request network error: {err}");
                return cool_down();
            }
        };

        let status = response.status();
        if !status.is_success() {
            log::warn!("[OfficialV2] github token request failed: {status}");
            return if github_token_failure_is_transient(status) {
                cool_down()
            } else {
                GithubTokenState::Unavailable
            };
        }

        #[derive(Debug, Deserialize)]
        struct GithubTokenResponse {
            #[serde(rename = "accessToken")]
            access_token: String,
        }

        let payload = match response.json::<GithubTokenResponse>().await {
            Ok(p) => p,
            Err(err) => {
                log::warn!("[OfficialV2] failed to parse github token response: {err}");
                return cool_down();
            }
        };
        let token = payload.access_token.trim();
        if token.is_empty() || token == "***" {
            log::info!("[OfficialV2] no GitHub token bound; keep using raw");
            return GithubTokenState::Unavailable;
        }
        GithubTokenState::Ready(token.to_string())
    }

    // GitHub 拒绝了缓存的 token（401），本次生命周期内不再使用
    async fn invalidate_github_token(&self, token: &str) {
        let mut state = self.github_token_state.lock().await;
        if let Some((_, cached)) = state.as_mut() {
            if matches!(cached, GithubTokenState::Ready(t) if t == token) {
                *cached = GithubTokenState::Unavailable;
            }
        }
    }

    // 把 raw.githubusercontent.com 地址改写成 GitHub Contents API 地址，
    // 带 ref 参数，请求时配合 Accept: application/vnd.github.raw 即可取回原始字节。
    // 支持 commit hash 以及 `refs/heads/<单段分支名>` 形式的引用。
    // 注意：多段分支名（如 refs/heads/feature/xxx）无法与路径可靠区分，
    // 当前项目实际只使用 commit hash 和 refs/heads/main，故暂不支持。
    fn raw_url_to_github_api(url: &str) -> Option<String> {
        let rest = url.strip_prefix("https://raw.githubusercontent.com/")?;
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() < 4 {
            return None;
        }
        let owner = parts[0];
        let repo = parts[1];

        // raw.githubusercontent.com/{owner}/{repo}/{ref...}/{path...}
        // ref 可能是单段 commit hash，也可能是 refs/heads/<branch> 或 refs/tags/<tag>
        let (git_ref, path_parts) = if parts[2] == "refs" {
            if parts.len() < 6 {
                return None;
            }
            (&parts[2..5], &parts[5..])
        } else {
            (&parts[2..3], &parts[3..])
        };

        let git_ref = git_ref.join("/");
        let path = path_parts
            .iter()
            .map(|s| urlencoding::encode(s))
            .collect::<Vec<_>>()
            .join("/");

        Some(format!(
            "https://api.github.com/repos/{owner}/{repo}/contents/{path}?ref={}",
            urlencoding::encode(&git_ref)
        ))
    }

    // 用缓存的 GitHub token 走 Contents API（5000/h）绕开 raw 限流。
    // 拿不到 token 或任何失败都返回 None，由调用方回退普通 raw 请求。
    async fn fetch_via_github_api(&self, api_url: &str) -> Option<hostio::http::Response> {
        let token = self.current_github_token().await?;

        let response = match crate::net::default_client()
            .get(api_url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github.raw")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                log::warn!(
                    "[OfficialV2] GitHub API request failed for {api_url}: {err}; fallback to raw"
                );
                return None;
            }
        };

        let status = response.status();
        if status.is_success() {
            return Some(response);
        }

        if status == StatusCode::UNAUTHORIZED {
            log::warn!("[OfficialV2] GitHub rejected cached token (401); disable it for this session");
            self.invalidate_github_token(&token).await;
        } else {
            log::warn!(
                "[OfficialV2] GitHub API returned {status} for {api_url}; fallback to raw"
            );
        }
        None
    }

    // 统一的 raw 拉取入口，返回未经 error_for_status 的响应，状态码由调用方处理。
    // 平时直接请求原 URL，不做任何前置请求；只有 Raw CDN 下真的撞了 GitHub 限流，
    // 才去取 GitHub token 改走 API，并记住“已被限流”，之后有 token 就直接走 API。
    async fn github_aware_send(
        &self,
        url: &str,
        cdn: GitHubCdn,
    ) -> anyhow::Result<hostio::http::Response> {
        let api_url = if cdn == GitHubCdn::Raw {
            Self::raw_url_to_github_api(url)
        } else {
            None
        };
        let rate_limited = self.raw_rate_limited.load(Ordering::Relaxed);

        if rate_limited {
            if let Some(api_url) = api_url.as_deref() {
                if let Some(response) = self.fetch_via_github_api(api_url).await {
                    return Ok(response);
                }
            }
        }

        let response = self.network.client(cdn).get(url).send().await?;
        let Some(api_url) = api_url else {
            return Ok(response);
        };
        if rate_limited || !is_github_rate_limited(response.status(), response.headers()) {
            return Ok(response);
        }

        log::warn!(
            "[OfficialV2] raw request rate limited ({}) for {url}; prefer GitHub API from now on",
            response.status()
        );
        self.raw_rate_limited.store(true, Ordering::Relaxed);
        Ok(self.fetch_via_github_api(&api_url).await.unwrap_or(response))
    }

    async fn resolve_source_cdn_download_url(
        &self,
        item_id: &str,
        device: Option<&str>,
    ) -> anyhow::Result<String> {
        let token = self.current_astrobox_token().await?;
        let base_url = self.current_account_source().await.astrobox_api_base_url();
        let request = SourceCdnDownloadRequest {
            id: item_id.to_string(),
            device: device
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            node: "edgeone",
        };
        let response = crate::net::default_client()
            .post(format!("{base_url}/source-cdn/download"))
            .header("X-ASTROBOX-TOKEN", token)
            .json(&request)
            .send()
            .await
            .context("failed to request official CDN download URL")?;
        let status = response.status();

        if status == StatusCode::FORBIDDEN {
            return Err(anyhow!("官方加速源需要 AstroBox Pro"));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(anyhow!("今日官方加速源流量已用完"));
        }
        if status == StatusCode::NOT_FOUND {
            return Err(anyhow!("官方加速源未找到此资源"));
        }

        let response = response
            .error_for_status()
            .context("official CDN download URL request failed")?
            .json::<SourceCdnDownloadResponse>()
            .await
            .context("failed to parse official CDN download URL")?;
        if !response.accelerated {
            log::info!("[OfficialV2] source CDN fallback to GitHub for {}", item_id);
        }
        Ok(response.url)
    }

    // 与服务端 buildCosKey 一致：official-source/{owner}/{repo}/{commit}/{path}
    fn image_cos_key(owner: &str, repo: &str, commit: &str, rel: &str) -> String {
        format!(
            "official-source/{}/{}/{}/{}",
            owner,
            repo,
            commit,
            rel.trim_start_matches('/')
        )
    }

    // 仅相对(同仓)路径可镜像/内联；绝对/外链/data 等返回 None 由调用方按原样处理
    fn relative_image_path(path: &str) -> Option<String> {
        let p = path.trim();
        if p.is_empty()
            || p.starts_with("http://")
            || p.starts_with("https://")
            || p.starts_with("data:")
            || p.starts_with("blob:")
            || p.starts_with("tauri:")
            || p.starts_with('/')
        {
            return None;
        }
        Some(p.trim_start_matches('/').to_string())
    }

    fn image_cache_get(&self, key: &str) -> Option<Arc<str>> {
        self.image_b64_cache.lock().ok()?.get(key).cloned()
    }

    fn image_cache_put(&self, key: &str, value: &str) {
        if let Ok(mut map) = self.image_b64_cache.lock() {
            // 内容不可变，溢出整清即可（无需 LRU）
            if map.len() >= IMAGE_B64_CACHE_CAP {
                map.clear();
            }
            map.insert(key.to_string(), Arc::from(value));
        }
    }

    // 抓取图片并编码为 data URI。优先用响应 content-type，否则按扩展名推断。
    async fn fetch_image_data_uri(url: &str) -> anyhow::Result<String> {
        let resp = crate::net::default_client()
            .get(url)
            .send()
            .await?
            .error_for_status()?;
        let content_type = resp
            .headers()
            .get(hostio::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let bytes = resp.bytes().await?;
        if bytes.len() > MAX_INLINE_IMAGE_BYTES {
            return Err(anyhow!("image too large to inline: {} bytes", bytes.len()));
        }
        let mime = content_type
            .filter(|c| c.starts_with("image/"))
            .unwrap_or_else(|| guess_image_mime(url).to_string());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(format!("data:{};base64,{}", mime, b64))
    }

    // 向服务端批量换取图片签名直链（每翻页一次），按资源 id 分组
    async fn resolve_source_cdn_image_urls(
        &self,
        items: HashMap<String, Vec<String>>,
    ) -> anyhow::Result<Vec<(String, Vec<SourceCdnImageEntry>)>> {
        let token = self.current_astrobox_token().await?;
        let base_url = self.current_account_source().await.astrobox_api_base_url();
        let request = SourceCdnImagesRequest {
            items: items
                .into_iter()
                .map(|(id, paths)| SourceCdnImagesItem { id, paths })
                .collect(),
            node: "edgeone",
        };
        let response = crate::net::default_client()
            .post(format!("{base_url}/source-cdn/images"))
            .header("X-ASTROBOX-TOKEN", token)
            .json(&request)
            .send()
            .await
            .context("failed to request official CDN image URLs")?;
        let status = response.status();
        if status == StatusCode::FORBIDDEN {
            return Err(anyhow!("官方加速源需要 AstroBox Pro"));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(anyhow!("图片加速请求过于频繁"));
        }
        let parsed = response
            .error_for_status()
            .context("official CDN image URL request failed")?
            .json::<SourceCdnImagesResponse>()
            .await
            .context("failed to parse official CDN image URLs")?;
        Ok(parsed
            .results
            .into_iter()
            .map(|r| (r.id, r.images))
            .collect())
    }

    // 把一组图片换成 base64 data URI，返回 cosKey -> data URI。
    // 任一步失败/非 Pro/未镜像，相应图片不入表，调用方回退原始 URL（webview 直连）。
    async fn inline_images(&self, refs: Vec<ImageRef>) -> HashMap<String, String> {
        let mut out: HashMap<String, String> = HashMap::new();
        if refs.is_empty() {
            return out;
        }

        // 按 cosKey 去重
        let mut by_key: HashMap<String, ImageRef> = HashMap::new();
        for r in refs {
            let key = Self::image_cos_key(&r.owner, &r.repo, &r.commit, &r.rel);
            by_key.entry(key).or_insert(r);
        }

        // 先吃缓存，剩下的按 id 分组去签发
        let mut items: HashMap<String, Vec<String>> = HashMap::new();
        let mut coords: HashMap<String, (String, String, String)> = HashMap::new();
        for (key, r) in by_key {
            if let Some(v) = self.image_cache_get(&key) {
                out.insert(key, v.to_string());
                continue;
            }
            items.entry(r.id.clone()).or_default().push(r.rel.clone());
            coords
                .entry(r.id.clone())
                .or_insert((r.owner, r.repo, r.commit));
        }
        if items.is_empty() {
            return out;
        }

        let signed = match self.resolve_source_cdn_image_urls(items).await {
            Ok(s) => s,
            Err(err) => {
                log::warn!("[OfficialV2] image sign failed: {err}");
                return out; // 仅返回缓存命中，其余回退原始 URL
            }
        };

        // 只内联加速直链；非加速(GitHub 兜底)留给调用方用原始 URL
        let mut tasks = Vec::new();
        for (id, entries) in signed {
            let Some((owner, repo, commit)) = coords.get(&id).cloned() else {
                continue;
            };
            for entry in entries {
                if !entry.accelerated {
                    continue;
                }
                let key =
                    Self::image_cos_key(&owner, &repo, &commit, entry.path.trim_start_matches('/'));
                let url = entry.url;
                tasks.push(async move {
                    match Self::fetch_image_data_uri(&url).await {
                        Ok(data) => Some((key, data)),
                        Err(err) => {
                            log::warn!("[OfficialV2] inline image failed {key}: {err}");
                            None
                        }
                    }
                });
            }
        }

        let results: Vec<Option<(String, String)>> = futures_util::stream::iter(tasks)
            .buffer_unordered(IMAGE_INLINE_CONCURRENCY)
            .collect()
            .await;
        for (key, data) in results.into_iter().flatten() {
            self.image_cache_put(&key, &data);
            out.insert(key, data);
        }
        out
    }

    pub async fn get_blog_markdown(&self, path: &str) -> anyhow::Result<String> {
        if self.sandbox_user.is_some() { anyhow::bail!("sandbox blog not found"); }
        let cdn = *self.cdn.load_full();
        let raw_url = format!(
            "https://raw.githubusercontent.com/AstralSightStudios/AstroBox-Repo/refs/heads/main/blogs/{}",
            path
        );
        let text = self
            .fetch_metadata(&raw_url, cdn, network::parse_markdown)
            .await?;

        // Replace naked raw.githubusercontent.com URLs
        let raw_re = Regex::new(
            r#"https://raw\.githubusercontent\.com/AstralSightStudios/AstroBox-Repo/[^)\s\"']+"#,
        )
        .unwrap();
        let text = raw_re.replace_all(&text, |caps: &regex::Captures<'_>| {
            let matched = caps.get(0).unwrap().as_str();
            // 博客正文里的图片/链接按「图片地址」改写（GitCode 镜像下走 raw.gitcode.com
            // 直出，而非 API 的 base64 JSON）。
            cdn.convert_asset_url(matched)
        });

        // Resolve relative paths in markdown links/images
        let base_dir = std::path::Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        if base_dir.is_empty() {
            return Ok(text.into_owned());
        }

        let rel_re = Regex::new(r"(!?\[[^\]]*\])\(([^)\s]+)\)").unwrap();
        let base_raw = format!(
            "https://raw.githubusercontent.com/AstralSightStudios/AstroBox-Repo/refs/heads/main/blogs/{}/",
            base_dir.trim_end_matches('/')
        );
        let text = rel_re.replace_all(&text, |caps: &regex::Captures<'_>| {
            let prefix = caps.get(1).unwrap().as_str();
            let link = caps.get(2).unwrap().as_str();
            if link.starts_with("http://")
                || link.starts_with("https://")
                || link.starts_with("data:")
                || link.starts_with('/')
            {
                format!("{}({})", prefix, link)
            } else {
                let resolved = format!("{}{}", base_raw, link.trim_start_matches('/'));
                format!("{}({})", prefix, cdn.convert_asset_url(&resolved))
            }
        });

        Ok(text.into_owned())
    }

    pub async fn get_manifest(
        &self,
        owner: &str,
        name: &str,
        commit_hash: &str,
    ) -> anyhow::Result<ManifestV2> {
        let cache_key = format!("{owner}/{name}@{commit_hash}");
        if let Ok(guard) = self.manifest_cache.lock() {
            if let Some(cached) = guard.get(&cache_key) {
                return Ok(cached.clone());
            }
        }
        let cdn = *self.cdn.load_full();
        let base = self.build_repo_raw_url(owner, name, commit_hash);
        let manifest = self
            .manifest_flights
            .run(format!("{}:{base}", cdn.id()), async {
                let url_v2 = format!("{base}/manifest_v2.json");
                let manifest = match self
                    .fetch_metadata(&url_v2, cdn, network::parse_manifest)
                    .await
                {
                    Ok(manifest) => Ok(manifest),
                    Err(error) if network::is_not_found(&error) => self
                        .fetch_metadata(&format!("{base}/manifest.json"), cdn, |bytes| {
                            let value = serde_json::from_slice(bytes)?;
                            super::legacyparse::manifest_v1_to_v2(value)
                        })
                        .await
                        .context("failed to fetch legacy manifest"),
                    Err(error) => Err(error),
                }?;
                Ok(manifest)
            })
            .await?;
        if let Ok(mut guard) = self.manifest_cache.lock() {
            if guard.len() >= 512 {
                guard.clear();
            }
            guard.insert(cache_key, manifest.clone());
        }
        Ok(manifest)
    }

    pub async fn resolve_download_entry(
        &self,
        item_id: String,
        device: String,
        trial: bool,
    ) -> anyhow::Result<ManifestDownloadV2> {
        let index = self.catalog.load().index.clone();
        let index_ref = index.clone();

        let item = index_ref
            .iter()
            .find(|entry| entry.id == item_id)
            .or_else(|| index_ref.iter().find(|entry| entry.name == item_id))
            .cloned()
            .ok_or_else(|| anyhow!("Item not found by id or name"))?;

        let manifest = self
            .get_manifest(&item.repo_owner, &item.repo_name, &item.repo_commit_hash)
            .await
            .with_context(|| format!("failed to fetch manifest for {}", item.name))?;

        let entries = if trial {
            manifest
                .ext
                .get("trialDownloads")
                .cloned()
                .map(serde_json::from_value::<HashMap<String, ManifestDownloadV2>>)
                .transpose()
                .with_context(|| "failed to parse trialDownloads")?
                .unwrap_or_default()
        } else {
            manifest.downloads.clone()
        };

        let mut entry = entries
            .get(&device)
            .or_else(|| entries.get("default"))
            .or_else(|| entries.values().next())
            .cloned()
            .ok_or_else(|| anyhow!("no downloadable artifact for device `{device}`"))?;

        if entry.display_name.is_none() {
            entry.display_name = self.device_map_id_to_name(&device);
        }

        let raw_url = self.download_raw_url(&item, &entry);
        entry.url = Some(self.cdn.load_full().convert_url(&raw_url));

        Ok(entry)
    }

    /// Canopus updates match native module ids and resource types exactly.
    /// Never fall back to an app/display name or another device's download.
    /// When the manifest says what the download needs (`canopus`) and the band's
    /// own report is given, a download the band cannot run is refused here.
    pub async fn resolve_canopus_download_entry(
        &self,
        module_id: &str,
        device: &str,
        band: Option<&CanopusDeviceCompat<'_>>,
    ) -> anyhow::Result<ManifestDownloadV2> {
        let index = self.catalog.load().index.clone();
        let item = index.iter().find(|item|
            item.id == module_id && item.restype == ResourceTypeV2::Canopus
        ).ok_or_else(|| anyhow!("Canopus module not found by exact id `{module_id}`"))?;
        let manifest = self.get_manifest(&item.repo_owner, &item.repo_name, &item.repo_commit_hash).await?;
        anyhow::ensure!(
            manifest.item.id == module_id && manifest.item.restype == ResourceTypeV2::Canopus,
            "manifest is not Canopus module `{module_id}`"
        );
        let mut entry = manifest.downloads.get(device)
            .or_else(|| manifest.downloads.get("default"))
            .cloned()
            .ok_or_else(|| anyhow!("no Canopus download for device `{device}` or default"))?;
        anyhow::ensure!(entry.file_name.to_ascii_lowercase().ends_with(".canopus"),
            "Canopus download must be a native .canopus package");
        anyhow::ensure!(entry.version_code.is_none_or(|v| v <= u64::from(u32::MAX)),
            "Canopus versionCode exceeds the native module ABI");
        if let (Some(needs), Some(band)) = (&entry.canopus, band) {
            needs.check(band).map_err(|reason| {
                anyhow!("Canopus download for `{module_id}` cannot run on this band: {reason}")
            })?;
        }
        if entry.display_name.is_none() {
            entry.display_name = self.device_map_id_to_name(device);
        }
        let raw_url = self.download_raw_url(item, &entry);
        entry.url = Some(self.cdn.load_full().convert_url(&raw_url));
        Ok(entry)
    }

    /// Resolve the display icon URL for an item by id (or name), if it exists
    /// in the in-memory index. Pure in-memory lookup, no network I/O.
    pub fn resolve_item_icon(&self, item_id: &str) -> Option<String> {
        let index = self.catalog.load().index.clone();
        let item = index
            .iter()
            .find(|entry| entry.id == item_id)
            .or_else(|| index.iter().find(|entry| entry.name == item_id))?;
        let base = self.build_repo_asset_url_by_index_item(item);
        Some(self.resolve_repo_asset_url(&base, &item.icon))
    }

    fn download_raw_url(&self, item: &IndexV2, entry: &ManifestDownloadV2) -> String {
        let base =
            self.build_repo_raw_url(&item.repo_owner, &item.repo_name, &item.repo_commit_hash);
        let path = entry
            .url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or(&entry.file_name);
        if path.starts_with("https://") || path.starts_with("http://") {
            path.to_string()
        } else {
            format!("{}/{}", base, path.trim_start_matches('/'))
        }
    }

    async fn download_resource(
        &self,
        item_id: String,
        device: String,
        progress_cb: Option<Box<dyn Fn(ProgressData) + Send>>,
        cancel: CancellationToken,
    ) -> anyhow::Result<PathBuf> {
        let index = self.catalog.load().index.clone();
        let index_ref = index.clone();

        // 优先根据id查找，找不到再跟名称
        // 这是为了兼容v1的manifest无id
        let item = index_ref
            .iter()
            .find(|entry| entry.id == item_id)
            .or_else(|| index_ref.iter().find(|entry| entry.name == item_id))
            .cloned()
            .ok_or_else(|| anyhow!("Item not found by id or name"))?;

        let manifest = cancel
            .run(self.get_manifest(&item.repo_owner, &item.repo_name, &item.repo_commit_hash))
            .await
            .ok_or_else(|| anyhow!("download_cancelled"))?
            .with_context(|| format!("failed to fetch manifest for {}", item.name))?;

        anyhow::ensure!(
            item.restype != ResourceTypeV2::Other && manifest.item.restype != ResourceTypeV2::Other,
            "other resources require a plugin installer"
        );
        anyhow::ensure!(
            item.restype != ResourceTypeV2::Series && manifest.item.restype != ResourceTypeV2::Series,
            "series resources must be downloaded via their bound model items"
        );
        let downloads = &manifest.downloads;
        let (resolved_device, download_entry) = downloads
            .get(&device)
            .map(|entry| (device.as_str(), entry))
            .or_else(|| downloads.get("default").map(|entry| ("default", entry)))
            .or_else(|| {
                downloads
                    .iter()
                    .next()
                    .map(|(key, entry)| (key.as_str(), entry))
            })
            .map(|(key, entry)| (key.to_string(), entry.clone()))
            .ok_or_else(|| anyhow!("no downloadable artifact for device `{device}`"))?;

        let mut file_name = download_entry.file_name.trim().to_string();
        if file_name.is_empty() {
            if let Some(url) = &download_entry.url {
                if let Ok(url) = hostio::http::Url::parse(url) {
                    if let Some(name) = url
                        .path_segments()
                        .and_then(|mut segments| segments.next_back())
                    {
                        file_name = name.to_string();
                    }
                }
            }
        }
        if file_name.is_empty() {
            return Err(anyhow!("download entry missing file name"));
        }

        let safe_file_name = sanitize_local_filename(&file_name);

        let cdn = *self.cdn.load_full();
        let raw_url = if cdn.uses_astrobox_source_cdn() {
            self.resolve_source_cdn_download_url(&item.id, Some(&resolved_device))
                .await?
        } else {
            self.download_raw_url(&item, &download_entry)
        };

        let root = self.cache_root().await?;
        let canonical_base =
            self.build_repo_raw_url(&item.repo_owner, &item.repo_name, &item.repo_commit_hash);
        let immutable = raw_url.starts_with(&format!("{canonical_base}/"))
            && (7..=40).contains(&item.repo_commit_hash.len())
            && item.repo_commit_hash.bytes().all(|b| b.is_ascii_hexdigit());
        let destination = unique_path(&root.join("downloads"), &safe_file_name);
        let cancel_id = format!("officialv2-{}-{}", item.id, hostio::rt::now_millis());
        let request = hostio::http::Download {
            identity: Some(format!(
                "{}\0{}\0{}\0{}\0{}",
                item.id, resolved_device, item.repo_commit_hash, download_entry.version, raw_url
            )),
            sources: self.network.downloads(&raw_url, cdn, immutable),
            resume_dir: Some(root.join("incomplete").to_string_lossy().into_owned()),
            destination: destination.to_string_lossy().into_owned(),
            sha256: download_entry.sha256.clone(),
            progress: None,
            cancel_id: Some(cancel_id.clone()),
        };
        // 进度经宿主消息流回到这里，再交给调用方的回调（回调只要求 Send，放进 Mutex 才能跨 await 共享）。
        let progress_cb = std::sync::Mutex::new(progress_cb);
        let download = hostio::ipc::with_progress(
            |progress| {
                let mut request = request.clone();
                request.progress = Some(progress);
                async move { hostio::http::download(&request).await }
            },
            |value| {
                let done = value["downloadedBytes"].as_u64().unwrap_or(0);
                let total = value["totalBytes"].as_u64().unwrap_or(0);
                let finished = value["finished"].as_bool().unwrap_or(false);
                if let Some(cb) = progress_cb.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                    cb(ProgressData {
                        progress: if finished {
                            1.0
                        } else if total == 0 {
                            0.0
                        } else {
                            (done as f64 / total as f64).clamp(0.0, 1.0) as f32
                        },
                        status: if finished {
                            "finished".into()
                        } else {
                            String::new()
                        },
                    });
                }
                async {}
            },
        );
        let result = match cancel.run(download).await {
            Some(result) => result.map_err(|err| anyhow!(err))?,
            None => {
                let _ = hostio::http::cancel_download(&cancel_id).await;
                return Err(anyhow!("download_cancelled"));
            }
        };
        Ok(PathBuf::from(result.path))
    }

    /// 查询路径只读当前目录快照里的覆盖层，不联网。
    fn localizations(&self, locales: &[String]) -> Option<Arc<localization::Index>> {
        (!locales.is_empty()).then(|| Arc::clone(&self.catalog.load().localization))
    }

    /// 刷新时和 CSV 并发取回扩展索引。它是可选的，失败或超时只记日志、返回 `None`，
    /// 不让刷新失败。预算要贴合真实网络：从大陆经各线路取这份 180KB 的文件要 1.5–2.5 秒。
    async fn fetch_localization(&self, cdn: GitHubCdn) -> Option<localization::Index> {
        let base = self.build_repo_raw_url(
            COMMUNITY_REPO_OWNER,
            COMMUNITY_REPO_NAME,
            LOCALIZATION_REPO_REF,
        );
        let url = format!("{base}/index_v2_ext.pb");
        let fetched = hostio::rt::timeout(
            LOCALIZATION_BUDGET,
            self.fetch_metadata_on(&self.localization_network, &url, cdn, localization::parse),
        )
        .await;
        match fetched {
            Ok(Ok(index)) => Some(index),
            Ok(Err(error)) => {
                log::warn!("[OfficialV2] localization index unavailable, showing default metadata: {error:#}");
                None
            }
            Err(_) => {
                log::warn!(
                    "[OfficialV2] localization index timed out after {}s, showing default metadata",
                    LOCALIZATION_BUDGET.as_secs()
                );
                None
            }
        }
    }

    async fn refresh_inner(&self, cfg: &str) -> anyhow::Result<()> {
        // 更新cdn
        let cfg: HashMap<String, _> = serde_json::from_str(cfg).unwrap_or(HashMap::new());
        let mut cdn: GitHubCdn = *cfg.get("cdn").unwrap_or(&GitHubCdn::Raw);
        // 后端兜底：source-cdn 型 pro 镜像（AstroBoxProMirror /
        // AstroBoxProMirrorWaterFlames）已在产品侧停用，前端仅开通前缀代理型
        // AboxMirror（uses_astrobox_source_cdn = false）。即使前端被绕过/残留
        // 值直通此处，也强制落回 Raw，绝不激活停用的 source-cdn 管线。
        if cdn.uses_astrobox_source_cdn() {
            log::warn!(
                "cdn `{}` is disabled; falling back to Raw",
                cdn.id()
            );
            cdn = GitHubCdn::Raw;
        }
        // 运行时前提兜底：AboxMirror 需要已登录 AstroBox 账号（前端还有 Pro
        // 档位判定，此处只兜「未登录」——覆盖 local_api HTTP 直通 /
        // device/update.rs 直读 localStorage 等绕过前端 sanitize 的旁路）。
        // 会员过期但仍在登录态属于前端守卫职责（后端无 VIP 档位体系）。
        if cdn == GitHubCdn::AboxMirror && self.current_astrobox_token().await.is_err() {
            log::warn!(
                "cdn `AboxMirror` requires a logged-in AstroBox account; falling back to Raw"
            );
            cdn = GitHubCdn::Raw;
        }
        self.cdn.store(Arc::new(cdn));
        if let Some(user) = &self.sandbox_user {
            return self.refresh_sandbox(user).await;
        }
        let base = self.build_repo_raw_url(
            COMMUNITY_REPO_OWNER,
            COMMUNITY_REPO_NAME,
            COMMUNITY_REPO_COMMIT,
        );
        let index_url = format!("{base}/index_v2.csv");
        let devices_url = format!("{base}/devices_v2.json");
        let explore_url = format!("{base}/explore_v2p1.jsonc");
        let (index, devices, explore, localization) = futures::join!(
            self.fetch_metadata(&index_url, cdn, network::parse_index),
            self.fetch_metadata(&devices_url, cdn, network::parse_devices),
            self.fetch_metadata(&explore_url, cdn, network::parse_explore),
            self.fetch_localization(cdn),
        );
        let explore = match explore {
            Ok(mut value) => self
                .normalize_explore_v2p1_payload(&mut value)
                .await
                .map(|()| value),
            Err(error) => Err(error),
        };
        publish_refresh(&self.catalog, &self.explore, index, devices, explore, localization)
    }
}

#[async_trait]
impl CommunityProvider for OfficialV2Provider {
    fn provider_name(&self) -> String {
        "OfficialV2".to_string()
    }
    fn state(&self) -> ProviderState {
        let state = self.state.load().clone();
        (*state).clone()
    }

    async fn refresh(&self, cfg: &str) -> anyhow::Result<()> {
        let key = serde_json::from_str::<serde_json::Value>(cfg)
            .unwrap_or(serde_json::Value::Null)
            .to_string();
        self.refresh_flights
            .run(key, async {
                let _lock = self.refresh_lock.lock().await;
                self.state.store(Arc::new(ProviderState::Updating));
                struct RefreshGuard<'a>(&'a ArcSwap<ProviderState>);
                impl Drop for RefreshGuard<'_> {
                    fn drop(&mut self) {
                        if matches!(self.0.load().as_ref(), ProviderState::Updating) {
                            self.0.store(Arc::new(ProviderState::Failed(
                                "provider refresh cancelled; retry".into(),
                            )));
                        }
                    }
                }
                let _guard = RefreshGuard(&self.state);
                // 失败必须落到 Failed 态：否则 UI 永远停留在 Updating，
                // 既看不到错误也不会触发重试。
                match self.refresh_inner(cfg).await {
                    Ok(()) => {
                        self.state.store(Arc::new(ProviderState::Ready));
                        Ok(())
                    }
                    Err(err) => {
                        log::error!("[OfficialV2] refresh failed: {err:#}");
                        self.state
                            .store(Arc::new(ProviderState::Failed(format!("{err:#}"))));
                        Err(err)
                    }
                }
            })
            .await
    }

    async fn get_page(
        &self,
        page: u32,
        limit: u32,
        search: SearchConfig,
    ) -> anyhow::Result<Vec<ManifestItemV2>> {
        self.get_page_localized(page, limit, search, None).await
    }

    async fn get_page_localized(
        &self,
        page: u32,
        limit: u32,
        search: SearchConfig,
        locale: Option<&str>,
    ) -> anyhow::Result<Vec<ManifestItemV2>> {
        let locales = locale.map(localization::locale_chain).unwrap_or_default();
        let translations = self.localizations(&locales);
        let display = |item: &IndexV2| translations.as_ref().map(|index| index.display(item, &locales)).unwrap_or_default();
        let localized_name_order = |item: &IndexV2| display(item).name.unwrap_or(&item.name).to_owned();
        let catalog = self.catalog.load_full();
        let index = catalog.index.clone();
        let mut filtered_index = (*index).clone();

        // 先根据搜索条件过滤整个索引
        if let Some(categories) = &search.category {
            let hide_paid = categories.contains(&HIDE_PAID.to_string());
            let hide_force_paid = categories.contains(&HIDE_FORCE_PAID.to_string());
            let selected_resource_types = [
                (QUICK_APP, ResourceTypeV2::QuickApp),
                (WATCHFACE, ResourceTypeV2::WatchFace),
                (CANOPUS, ResourceTypeV2::Canopus),
                (RES_PACK, ResourceTypeV2::ResPack),
                (SERIES, ResourceTypeV2::Series),
                (OTHER, ResourceTypeV2::Other),
            ]
            .into_iter()
            .filter_map(|(category, resource_type)| {
                categories
                    .iter()
                    .any(|selected| selected == category)
                    .then_some(resource_type)
            })
            .collect::<Vec<_>>();
            let mut devices = Vec::new();

            catalog
                .device_map
                .xiaomi
                .values()
                .filter(|e| categories.contains(&e.name))
                .for_each(|e| {
                    devices.push(e.id.clone());
                });

            filtered_index.retain(|item| {
                (item
                    .devices
                    .iter()
                    .any(|category| devices.contains(category))
                    || devices.is_empty())
                    && !(item.paid_type == PaidTypeV2::ForcePaid && hide_force_paid)
                    && !(item.paid_type == PaidTypeV2::Paid && hide_paid)
                    && (selected_resource_types.is_empty()
                        || selected_resource_types.contains(&item.restype))
            });
        }

        let keyword_trimmed = search.filter.as_deref().map(str::trim).unwrap_or("");
        filtered_index.retain(|item| {
            should_include_for_unlisted_visibility(
                &item.tags,
                (!keyword_trimmed.is_empty()).then_some(keyword_trimmed),
            )
        });

        if let Some(tags) = &search.tags {
            let requested = normalize_requested_tags(tags);
            if !requested.is_empty() {
                filtered_index.retain(|item| matches_any_requested_tag(&item.tags, &requested));
            }
        }

        if let Some(keyword) = &search.filter {
            if !keyword.is_empty() {
                let exact_system_tag = is_exact_system_tag_query(keyword);
                let keyword_lower = keyword.to_ascii_lowercase();
                // memchr: 预编译 needle，循环内零分配子串搜索
                let keyword_finder = Finder::new(keyword_lower.as_bytes());
                let localized_keyword = keyword.to_lowercase();
                // ib-pinyin: 预编译拼音匹配器（简拼 + 全拼），支持中文名称/标签
                // 注意：query 必须小写化——大写字母只匹配字母、不匹配拼音（如 Muyu 匹配不上 木鱼）
                let pinyin_matcher = PinyinMatcher::builder(keyword_lower.as_str())
                    .pinyin_notations(PinyinNotation::Ascii | PinyinNotation::AsciiFirstLetter)
                    .build();

                filtered_index.retain(|item| {
                    let searchable_tag = |tag: &String| exact_system_tag || !is_system_visibility_tag(tag);
                    // id 前缀匹配（忽略大小写）：如输入 com.searchstars 可搜到 com.searchstars.hyperbilibili
                    if item
                        .id
                        .get(..keyword.len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(keyword.as_str()))
                    {
                        return true;
                    }
                    // 快速路径：原始文本 memchr 子串匹配（零分配）
                    if keyword_finder.find(item.name.as_bytes()).is_some()
                        || keyword_finder.find(item.repo_owner.as_bytes()).is_some()
                        || item
                            .tags
                            .iter()
                            .filter(|t| searchable_tag(t))
                            .any(|t| keyword_finder.find(t.as_bytes()).is_some())
                    {
                        return true;
                    }
                    // 大小写不敏感路径：小写化后再匹配
                    if keyword_finder
                        .find(item.name.to_ascii_lowercase().as_bytes())
                        .is_some()
                        || keyword_finder
                            .find(item.repo_owner.to_ascii_lowercase().as_bytes())
                            .is_some()
                        || item
                            .tags
                            .iter()
                            .filter(|t| searchable_tag(t))
                            .any(|t| {
                                keyword_finder
                                    .find(t.to_ascii_lowercase().as_bytes())
                                    .is_some()
                            })
                    {
                        return true;
                    }
                    if !exact_system_tag && display(item).name.is_some_and(|name| {
                        name.to_lowercase().contains(&localized_keyword) || pinyin_matcher.is_match(name)
                    }) {
                        return true;
                    }
                    // 拼音匹配路径：中文名称/标签/作者支持简拼与全拼搜索
                    pinyin_matcher.is_match(&item.name)
                        || pinyin_matcher.is_match(&item.repo_owner)
                        || item
                            .tags
                            .iter()
                            .filter(|t| searchable_tag(t))
                            .any(|t| pinyin_matcher.is_match(t))
                });
            }
        }

        // 对过滤后的结果进行排序
        // 注意：ThreadRng 非 Send，必须在后续 .await 之前丢弃，故就地取用
        match &search.sort {
            SortRuleV2::Random => filtered_index.shuffle(&mut rand::rng()),
            SortRuleV2::Name => {
                if translations.is_some() {
                    filtered_index.sort_by_cached_key(localized_name_order);
                } else {
                    filtered_index.sort_by(|a, b| a.name.cmp(&b.name));
                }
            }
            SortRuleV2::Time => {
                filtered_index.reverse();
            }
        };

        // 对过滤并排序后的结果分页
        let start = (page as usize) * (limit as usize);
        if start >= filtered_index.len() {
            return Ok(Vec::new());
        }

        let end = std::cmp::min(start + limit as usize, filtered_index.len());
        let target_page = &filtered_index[start..end];

        let mut ret = Vec::with_capacity(target_page.len());
        for item in target_page {
            let display = display(item);
            let base = self.build_repo_asset_url_by_index_item(item);
            let cover = format!("{base}/{}", display.cover.unwrap_or(&item.cover));
            ret.push(ManifestItemV2 {
                id: item.id.clone(),
                name: display.name.unwrap_or(&item.name).to_owned(),
                preview: vec![cover.clone()],
                icon: format!("{base}/{}", display.icon.unwrap_or(&item.icon)),
                cover,
                paid_type: Some(item.paid_type.clone()),
                restype: item.restype.clone(),
                ..Default::default()
            });
        }

        // 官方镜像源：把本页 icon/cover 经境内 CDN 内联为 base64，避免 webview 直连 GitHub
        if self.cdn.load_full().uses_astrobox_source_cdn() {
            let mut refs = Vec::new();
            for item in target_page {
                let display = display(item);
                for rel in [display.icon.unwrap_or(&item.icon), display.cover.unwrap_or(&item.cover)] {
                    if let Some(rel) = Self::relative_image_path(rel) {
                        refs.push(ImageRef {
                            id: item.id.clone(),
                            owner: item.repo_owner.clone(),
                            repo: item.repo_name.clone(),
                            commit: item.repo_commit_hash.clone(),
                            rel,
                        });
                    }
                }
            }
            let inlined = self.inline_images(refs).await;
            if !inlined.is_empty() {
                for (ret_item, idx) in ret.iter_mut().zip(target_page.iter()) {
                    let display = display(idx);
                    let key = |rel: &str| {
                        Self::image_cos_key(
                            &idx.repo_owner,
                            &idx.repo_name,
                            &idx.repo_commit_hash,
                            rel.trim_start_matches('/'),
                        )
                    };
                    if let Some(data) = inlined.get(&key(display.icon.unwrap_or(&idx.icon))) {
                        ret_item.icon = data.clone();
                    }
                    if let Some(data) = inlined.get(&key(display.cover.unwrap_or(&idx.cover))) {
                        ret_item.cover = data.clone();
                        ret_item.preview = vec![data.clone()];
                    }
                }
            }
        }

        Ok(ret)
    }

    async fn get_categories(&self) -> anyhow::Result<Vec<String>> {
        let mut categories = vec![
            HIDE_PAID.to_string(),
            HIDE_FORCE_PAID.to_string(),
            QUICK_APP.to_string(),
            WATCHFACE.to_string(),
            CANOPUS.to_string(),
            RES_PACK.to_string(),
            SERIES.to_string(),
            OTHER.to_string(),
        ];

        let device_map = self.catalog.load().device_map.clone();
        device_map
            .xiaomi
            .values()
            .collect::<Vec<_>>()
            .iter()
            .for_each(|xmdev| {
                if !categories.contains(&xmdev.name) {
                    categories.push(xmdev.name.clone());
                }
            });

        // TODO: 在支持Vivo设备后也显示vivo设备的分类

        Ok(categories)
    }
    async fn get_item_manifest(&self, item_id: String) -> anyhow::Result<ManifestV2> {
        self.get_item_manifest_localized(item_id, None).await
    }

    async fn get_item_manifest_localized(&self, item_id: String, locale: Option<&str>) -> anyhow::Result<ManifestV2> {
        let index = self.catalog.load().index.clone();
        let target_item = index.iter().find(|item| item.id == item_id);

        if let Some(item) = target_item {
            let locales = locale.map(localization::locale_chain).unwrap_or_default();
            let translations = self.localizations(&locales);
            let mut manifest = self
                .get_manifest(&item.repo_owner, &item.repo_name, &item.repo_commit_hash)
                .await?;
            let display = translations.as_ref().map(|index| index.display(item, &locales)).unwrap_or_default();
            if let Some(name) = display.name {
                manifest.item.name = name.to_owned();
            }
            if let Some(description) = display.description {
                manifest.item.description = description.to_owned();
            }

            for (device_id, download) in manifest.downloads.iter_mut() {
                download.display_name = self.device_map_id_to_name(device_id);
            }

            let base = self.build_repo_asset_url_by_index_item(item);
            let cover_path = display.cover.unwrap_or(&manifest.item.cover);
            let icon_path = display.icon.unwrap_or(&item.icon);
            let preview_paths = display.preview.unwrap_or(&manifest.item.preview);
            let mut cover = self.resolve_repo_asset_url(&base, cover_path);
            let mut preview = preview_paths.iter().map(|p| self.resolve_repo_asset_url(&base, p)).collect::<Vec<_>>();
            let mut icon = self.resolve_repo_asset_url(&base, icon_path);

            // 仅系列类型（series）解析 ext.series.items[i].image 的相对路径并纳入境内 CDN 内联
            let mut series_image_paths: Vec<(usize, String)> = Vec::new();
            if item.restype == ResourceTypeV2::Series || manifest.item.restype == ResourceTypeV2::Series {
                if let Some(items) = manifest
                    .ext
                    .get_mut("series")
                    .and_then(|s| s.get_mut("items"))
                    .and_then(|v| v.as_array_mut())
                {
                    for (idx, entry) in items.iter_mut().enumerate() {
                        if let Some(raw_img) = entry.get("image").and_then(|v| v.as_str()) {
                            let trimmed = raw_img.trim().to_owned();
                            if !trimmed.is_empty() {
                                let resolved = self.resolve_repo_asset_url(&base, &trimmed);
                                series_image_paths.push((idx, trimmed));
                                if let Some(obj) = entry.as_object_mut() {
                                    obj.insert("image".to_owned(), serde_json::Value::String(resolved));
                                }
                            }
                        }
                    }
                }
            }

            // 官方镜像源：详情页图片同样经境内 CDN 内联为 base64
            if self.cdn.load_full().uses_astrobox_source_cdn() {
                let (owner, repo, commit) = (
                    item.repo_owner.clone(),
                    item.repo_name.clone(),
                    item.repo_commit_hash.clone(),
                );
                let mut refs = Vec::new();
                let rels = [icon_path, cover_path]
                    .into_iter()
                    .chain(preview_paths.iter().map(String::as_str))
                    .chain(series_image_paths.iter().map(|(_, p)| p.as_str()));
                for rel in rels {
                    if let Some(rel) = Self::relative_image_path(rel) {
                        refs.push(ImageRef {
                            id: item.id.clone(),
                            owner: owner.clone(),
                            repo: repo.clone(),
                            commit: commit.clone(),
                            rel,
                        });
                    }
                }

                let inlined = self.inline_images(refs).await;
                if !inlined.is_empty() {
                    let lookup = |rel: &str| -> Option<String> {
                        let rel = Self::relative_image_path(rel)?;
                        inlined
                            .get(&Self::image_cos_key(&owner, &repo, &commit, &rel))
                            .cloned()
                    };
                    if let Some(data) = lookup(icon_path) {
                        icon = data;
                    }
                    if let Some(data) = lookup(cover_path) {
                        cover = data;
                    }
                    preview = preview_paths.iter()
                        .zip(preview.into_iter())
                        .map(|(rel, fallback)| lookup(rel).unwrap_or(fallback))
                        .collect();
                    if !series_image_paths.is_empty() {
                        if let Some(items) = manifest
                            .ext
                            .get_mut("series")
                            .and_then(|s| s.get_mut("items"))
                            .and_then(|v| v.as_array_mut())
                        {
                            for (idx, rel) in &series_image_paths {
                                if let Some(data) = lookup(rel) {
                                    if let Some(obj) = items.get_mut(*idx).and_then(|v| v.as_object_mut()) {
                                        obj.insert("image".to_owned(), serde_json::Value::String(data));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            Ok(ManifestV2 {
                item: ManifestItemV2 {
                    icon,
                    preview,
                    cover,
                    paid_type: Some(item.paid_type.clone()),
                    ..manifest.item
                },
                ..manifest
            })
        } else {
            Err(anyhow::anyhow!("Item not found"))
        }
    }

    async fn download(
        &self,
        item_id: String,
        device: String,
        progress_cb: Option<Box<dyn Fn(ProgressData) + Send>>,
    ) -> anyhow::Result<PathBuf> {
        self.download_resource(item_id, device, progress_cb, CancellationToken::new())
            .await
    }

    async fn download_with_cancel(
        &self,
        item_id: String,
        device: String,
        progress_cb: Option<Box<dyn Fn(ProgressData) + Send>>,
        cancel: CancellationToken,
    ) -> anyhow::Result<PathBuf> {
        // Metadata preparation is cancellable too; the engine itself drains its
        // file writers cooperatively rather than dropping an active download.
        self.download_resource(item_id, device, progress_cb, cancel)
            .await
    }

    async fn get_total_items(&self) -> anyhow::Result<u64> {
        Ok(self.catalog.load().index.len() as u64)
    }

    async fn probe_download_size(
        &self,
        item_id: String,
        device: String,
    ) -> anyhow::Result<Option<u64>> {
        let entry = self.resolve_download_entry(item_id, device, false).await?;
        let url = entry.url.clone().context("download url missing")?;
        let cdn = *self.cdn.load_full();
        hostio::http::probe_size(&self.network.download_source(cdn, url))
            .await
            .map_err(|err| anyhow!(err))
    }
}

// raw.githubusercontent.com 限流时返回 429；GitHub 也会用 403 加限流头表示限流
// （x-ratelimit-remaining: 0 或带 retry-after）。普通的 403 / 404 不算限流。
/// 下载落地路径：随机前缀 + 清洗过的文件名（与 netcfg 的 `unique_path` 一致）。
fn unique_path(root: &std::path::Path, name: &str) -> PathBuf {
    let name = name
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    let name = name.trim().trim_matches('.');
    let name = if name.is_empty() { "download.bin" } else { name };
    root.join(format!("{:016x}-{name}", rand::random::<u64>()))
}

fn is_github_rate_limited(status: StatusCode, headers: &HeaderMap) -> bool {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return true;
    }
    if status != StatusCode::FORBIDDEN {
        return false;
    }
    let remaining_exhausted = headers
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim() == "0");
    remaining_exhausted || headers.contains_key(hostio::http::header::RETRY_AFTER)
}

// 取 GitHub token 失败时是否属于暂时性错误（冷却后可重试）。
// 429 包括服务端 nginx 对该接口的限流；401 / 403 等其余 4xx 视为确定结果。
fn github_token_failure_is_transient(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
}

fn strip_zero_width(input: &str) -> String {
    input
        .chars()
        .filter(|c| !matches!(*c, '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}'))
        .collect()
}

const SYSTEM_NSFW_TAG: &str = "<__NSFW__>";
const SYSTEM_NSFW_NO_BLUR_TAG: &str = "<__NSFW_NO_BLUR__>";
const UNLISTED_SEARCHABLE_TAG: &str = "<__UNLISTED_SEARCHABLE__>";
const UNLISTED_HIDDEN_TAG: &str = "<__UNLISTED_HIDDEN__>";

fn is_system_visibility_tag(tag: &str) -> bool {
    let trimmed = tag.trim();
    trimmed.eq_ignore_ascii_case(SYSTEM_NSFW_TAG)
        || trimmed.eq_ignore_ascii_case(SYSTEM_NSFW_NO_BLUR_TAG)
        || trimmed.eq_ignore_ascii_case(UNLISTED_SEARCHABLE_TAG)
        || trimmed.eq_ignore_ascii_case(UNLISTED_HIDDEN_TAG)
}

fn is_exact_system_tag_query(keyword: &str) -> bool {
    is_system_visibility_tag(keyword)
}

fn has_index_tag(tags: &[String], target: &str) -> bool {
    tags.iter().any(|t| t.trim().eq_ignore_ascii_case(target))
}

fn normalize_requested_tags(tags: &[String]) -> Vec<String> {
    tags.iter()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty() && !is_system_visibility_tag(tag))
        .map(str::to_lowercase)
        .collect()
}

fn matches_any_requested_tag(item_tags: &[String], requested_lower: &[String]) -> bool {
    item_tags.iter().any(|tag| {
        let trimmed = tag.trim();
        if trimmed.is_empty() || is_system_visibility_tag(trimmed) {
            return false;
        }
        let lower = trimmed.to_lowercase();
        requested_lower.iter().any(|wanted| wanted == &lower)
    })
}

fn should_include_for_unlisted_visibility(tags: &[String], keyword: Option<&str>) -> bool {
    let trimmed = keyword.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return !has_index_tag(tags, UNLISTED_SEARCHABLE_TAG)
            && !has_index_tag(tags, UNLISTED_HIDDEN_TAG);
    }
    if is_exact_system_tag_query(trimmed) {
        return true;
    }
    !has_index_tag(tags, UNLISTED_HIDDEN_TAG)
}

fn sanitize_local_filename(input: &str) -> String {
    let forbidden = ['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

    let mut s: String = input
        .chars()
        .map(|c| if forbidden.contains(&c) { '_' } else { c })
        .collect();

    s = s.trim().to_string();

    if s.is_empty() || s == "." || s == ".." {
        s = "download".to_string();
    }

    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_device_map_never_publishes_half_of_a_new_catalog() {
        let catalog = ArcSwap::from_pointee(Catalog {
            index: Arc::new(Vec::new()),
            device_map: Arc::new(DeviceMapV2::default()),
            localization: Arc::new(localization::Index::default()),
        });
        let old = catalog.load_full();
        let explore = ArcSwap::from_pointee(ExploreState {
            value: Arc::new(serde_json::Value::Null),
            error: None,
        });
        assert!(
            publish_refresh(
                &catalog,
                &explore,
                Ok(Vec::new()),
                Err(anyhow!("offline")),
                Ok(serde_json::json!({"sections":[]})),
                None
            )
            .is_err()
        );
        assert!(Arc::ptr_eq(&old, &catalog.load_full()));
    }

    #[test]
    fn exploration_failure_does_not_block_a_valid_catalog() {
        let catalog = ArcSwap::from_pointee(Catalog {
            index: Arc::new(Vec::new()),
            device_map: Arc::new(DeviceMapV2::default()),
            localization: Arc::new(localization::Index::default()),
        });
        let old = catalog.load_full();
        let explore = ArcSwap::from_pointee(ExploreState {
            value: Arc::new(serde_json::Value::Null),
            error: None,
        });
        publish_refresh(
            &catalog,
            &explore,
            Ok(Vec::new()),
            Ok(DeviceMapV2::default()),
            Err(anyhow!("explore unavailable")),
            None,
        )
        .unwrap();
        assert!(!Arc::ptr_eq(&old, &catalog.load_full()));
        assert_eq!(explore.load().error.as_deref(), Some("explore unavailable"));
    }

    #[test]
    fn exploration_failure_keeps_payload_loaded_earlier_in_this_run() {
        let catalog = ArcSwap::from_pointee(Catalog {
            index: Arc::new(Vec::new()),
            device_map: Arc::new(DeviceMapV2::default()),
            localization: Arc::new(localization::Index::default()),
        });
        let explore = ArcSwap::from_pointee(ExploreState {
            value: Arc::new(serde_json::json!({"sections":[]})),
            error: None,
        });
        publish_refresh(
            &catalog,
            &explore,
            Ok(Vec::new()),
            Ok(DeviceMapV2::default()),
            Err(anyhow!("explore unavailable")),
            None,
        )
        .unwrap();
        assert!(explore.load().error.is_none());
        assert!(!explore.load().value.is_null());
    }

    #[test]
    fn a_failed_overlay_fetch_keeps_the_previous_overlay_and_a_fresh_one_replaces_it() {
        let catalog = ArcSwap::from_pointee(Catalog {
            index: Arc::new(Vec::new()),
            device_map: Arc::new(DeviceMapV2::default()),
            localization: Arc::new(localization::Index::default()),
        });
        let explore = ArcSwap::from_pointee(ExploreState {
            value: Arc::new(serde_json::Value::Null),
            error: None,
        });
        let publish = |overlay| {
            publish_refresh(
                &catalog,
                &explore,
                Ok(Vec::new()),
                Ok(DeviceMapV2::default()),
                Ok(serde_json::json!({"sections":[]})),
                overlay,
            )
            .unwrap()
        };
        let first = Arc::clone(&catalog.load().localization);
        publish(None);
        assert!(Arc::ptr_eq(&first, &catalog.load().localization), "a failed fetch must keep the overlay");
        publish(Some(localization::Index::default()));
        assert!(!Arc::ptr_eq(&first, &catalog.load().localization), "a fresh fetch must replace it");
    }

    #[test]
    fn raw_url_to_github_api_basic() {
        assert_eq!(
            OfficialV2Provider::raw_url_to_github_api(
                "https://raw.githubusercontent.com/AstralSightStudios/AstroBox-Repo/refs/heads/main/index_v2.csv"
            ),
            Some("https://api.github.com/repos/AstralSightStudios/AstroBox-Repo/contents/index_v2.csv?ref=refs%2Fheads%2Fmain".to_string())
        );
    }

    #[test]
    fn raw_url_to_github_api_with_commit_and_nested_path() {
        assert_eq!(
            OfficialV2Provider::raw_url_to_github_api(
                "https://raw.githubusercontent.com/owner/repo/abc123/manifest_v2.json"
            ),
            Some("https://api.github.com/repos/owner/repo/contents/manifest_v2.json?ref=abc123".to_string())
        );
    }

    #[test]
    fn raw_url_to_github_api_encodes_path() {
        assert_eq!(
            OfficialV2Provider::raw_url_to_github_api(
                "https://raw.githubusercontent.com/owner/repo/abc123/path/with spaces/file.json"
            ),
            Some("https://api.github.com/repos/owner/repo/contents/path/with%20spaces/file.json?ref=abc123".to_string())
        );
    }

    #[test]
    fn raw_url_to_github_api_rejects_non_raw() {
        assert_eq!(
            OfficialV2Provider::raw_url_to_github_api(
                "https://example.com/owner/repo/abc123/file.json"
            ),
            None
        );
    }

    #[test]
    fn raw_url_to_github_api_multi_segment_branch_is_documented_limitation() {
        // 多段分支名无法与路径可靠区分，当前实现按 refs/heads/{第一段} 解析。
        // 这是已知限制；项目实际只使用 commit hash 和 refs/heads/main。
        assert_eq!(
            OfficialV2Provider::raw_url_to_github_api(
                "https://raw.githubusercontent.com/owner/repo/refs/heads/feature/xxx/file.json"
            ),
            Some("https://api.github.com/repos/owner/repo/contents/xxx/file.json?ref=refs%2Fheads%2Ffeature".to_string())
        );
    }

    #[test]
    fn github_rate_limit_detects_429() {
        assert!(is_github_rate_limited(
            StatusCode::TOO_MANY_REQUESTS,
            &HeaderMap::new()
        ));
    }

    #[test]
    fn github_rate_limit_detects_403_with_ratelimit_headers() {
        let mut exhausted = HeaderMap::new();
        exhausted.insert("x-ratelimit-remaining", "0".parse().unwrap());
        assert!(is_github_rate_limited(StatusCode::FORBIDDEN, &exhausted));

        let mut retry_after = HeaderMap::new();
        retry_after.insert(hostio::http::header::RETRY_AFTER, "60".parse().unwrap());
        assert!(is_github_rate_limited(StatusCode::FORBIDDEN, &retry_after));
    }

    #[test]
    fn github_rate_limit_ignores_plain_errors() {
        let mut remaining = HeaderMap::new();
        remaining.insert("x-ratelimit-remaining", "42".parse().unwrap());
        assert!(!is_github_rate_limited(StatusCode::FORBIDDEN, &remaining));
        assert!(!is_github_rate_limited(StatusCode::FORBIDDEN, &HeaderMap::new()));
        assert!(!is_github_rate_limited(StatusCode::NOT_FOUND, &HeaderMap::new()));
        assert!(!is_github_rate_limited(StatusCode::OK, &HeaderMap::new()));
    }

    #[test]
    fn github_token_failure_transient_classification() {
        assert!(github_token_failure_is_transient(StatusCode::TOO_MANY_REQUESTS));
        assert!(github_token_failure_is_transient(StatusCode::BAD_GATEWAY));
        assert!(github_token_failure_is_transient(StatusCode::SERVICE_UNAVAILABLE));
        assert!(github_token_failure_is_transient(StatusCode::REQUEST_TIMEOUT));
        assert!(!github_token_failure_is_transient(StatusCode::UNAUTHORIZED));
        assert!(!github_token_failure_is_transient(StatusCode::FORBIDDEN));
        assert!(!github_token_failure_is_transient(StatusCode::NOT_FOUND));
    }

    #[test]
    fn parse_jsonc_strips_comments_and_trailing_commas() {
        let input = r#"{
            // line comment
            "url": "https://example.com//path",
            "cards": [
                { "id": 1, }, /* block */
                { "id": 2, },
            ],
        }"#;
        let value = parse_jsonc(input).unwrap();
        assert_eq!(value["url"], "https://example.com//path");
        assert_eq!(value["cards"][0]["id"], 1);
        assert_eq!(value["cards"][1]["id"], 2);
    }

    #[test]
    fn parse_jsonc_rejects_invalid_json() {
        assert!(parse_jsonc("{ not json").is_err());
    }

    #[test]
    fn is_absolute_url_matches_schemes_and_relative() {
        assert!(is_absolute_url("https://raw.githubusercontent.com/a/b/c.png"));
        assert!(is_absolute_url("data:image/png;base64,xxx"));
        assert!(is_absolute_url("//example.com/x.png"));
        assert!(!is_absolute_url("blogs/hero/a.png"));
        assert!(!is_absolute_url(""));
    }

    #[test]
    fn parse_community_repo_raw_url_roundtrip() {
        let raw = "https://raw.githubusercontent.com/AstralSightStudios/AstroBox-Repo/refs/heads/main/blogs/hero/a.png";
        assert_eq!(
            parse_community_repo_raw_url(raw),
            Some("blogs/hero/a.png".to_string())
        );
        assert_eq!(
            parse_community_repo_raw_url("https://raw.githubusercontent.com/other/repo/main/x.png"),
            None
        );
    }

    #[test]
    fn resolve_explore_v2p1_asset_url_resolves_relative() {
        assert_eq!(
            resolve_explore_v2p1_asset_url("hero/a.png"),
            "https://raw.githubusercontent.com/AstralSightStudios/AstroBox-Repo/refs/heads/main/blogs/hero/a.png"
        );
        assert_eq!(
            resolve_explore_v2p1_asset_url("https://cdn.example.com/a.png"),
            "https://cdn.example.com/a.png"
        );
        assert_eq!(resolve_explore_v2p1_asset_url(""), "");
    }

    #[test]
    fn set_value_at_path_nested_keys_and_indexes() {
        let mut value = serde_json::json!({
            "sections": [ { "cards": [ { "backgroundImg": "old.png" } ] } ]
        });
        let path = vec![
            PathSegment::Key("sections".into()),
            PathSegment::Index(0),
            PathSegment::Key("cards".into()),
            PathSegment::Index(0),
            PathSegment::Key("backgroundImg".into()),
        ];
        set_value_at_path(&mut value, &path, serde_json::Value::String("new.png".into()));
        assert_eq!(value["sections"][0]["cards"][0]["backgroundImg"], "new.png");
    }

    #[test]
    fn collect_explore_v2p1_assets_finds_asset_fields() {
        let value = serde_json::json!({
            "customSections": [],
            "sections": [
                {
                    "cards": [
                        { "type": "blog", "backgroundImg": "hero/a.png", "url": "https://x" },
                        { "type": "author", "avatarUrl": "authors/b.png" },
                        { "type": "resource", "resourceId": "r1" },
                    ]
                }
            ]
        });
        let mut refs = Vec::new();
        collect_explore_v2p1_assets(&value, &mut Vec::new(), &mut refs);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].raw_url, "https://raw.githubusercontent.com/AstralSightStudios/AstroBox-Repo/refs/heads/main/blogs/hero/a.png");
        assert_eq!(refs[1].raw_url, "https://raw.githubusercontent.com/AstralSightStudios/AstroBox-Repo/refs/heads/main/blogs/authors/b.png");
    }

    #[test]
    fn pinyin_matcher_matches_chinese_names() {
        use ib_pinyin::{matcher::PinyinMatcher, pinyin::PinyinNotation};
        fn build(q: &str) -> PinyinMatcher<'_> {
            PinyinMatcher::builder(q)
                .pinyin_notations(PinyinNotation::Ascii | PinyinNotation::AsciiFirstLetter)
                .build()
        }
        // 全拼
        assert!(build("muyu").is_match("木鱼Pro"));
        // 简拼
        assert!(build("my").is_match("木鱼Pro"));
        // 中英混合（全拼 + 字母）
        assert!(build("muyupro").is_match("木鱼Pro"));
        // 无关拼音不匹配
        assert!(!build("muma").is_match("木鱼Pro"));
        // 大小写混合/大写 query（如输入法自动大写）必须先小写化才能命中拼音
        for raw in ["Muyu", "MUYU", "MuyuPro"] {
            let query = raw.to_ascii_lowercase();
            assert!(build(&query).is_match("木鱼Pro"), "raw query: {raw}");
        }
        // 中文 query 不误伤纯英文资源名
        assert!(!build("木鱼").is_match("MiBand 8"));
    }

    #[test]
    fn id_prefix_matching_semantics() {
        // 与 get_page 一致的 id 前缀匹配逻辑（忽略大小写、UTF-8 安全切片）
        let matches = |id: &str, kw: &str| {
            id.get(..kw.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(kw))
        };
        assert!(matches("com.searchstars.hyperbilibili", "com.searchstars"));
        assert!(matches("COM.SearchStars.HyperBiliBili", "com.searchstars"));
        assert!(matches("LegacyItem1", "legacy"));
        assert!(!matches("com.a.b", "com.searchstars"));
        assert!(!matches("abc", "abcd"));
        // 中文字节安全：不会因切片落在字符中间而 panic
        assert!(!matches("abc", "木鱼"));
    }

    #[test]
    fn unlisted_visibility_rules_match_browse_search_and_system_queries() {
        let public_tags = vec!["工具".to_string()];
        let searchable_tags = vec!["工具".to_string(), UNLISTED_SEARCHABLE_TAG.to_string()];
        let hidden_tags = vec!["工具".to_string(), UNLISTED_HIDDEN_TAG.to_string()];

        // 浏览（无关键词）：过滤 searchable 和 hidden
        assert!(should_include_for_unlisted_visibility(&public_tags, None));
        assert!(!should_include_for_unlisted_visibility(&searchable_tags, None));
        assert!(!should_include_for_unlisted_visibility(&hidden_tags, None));
        assert!(!should_include_for_unlisted_visibility(&searchable_tags, Some("   ")));

        // 普通关键词搜索：放行 searchable，继续过滤 hidden
        assert!(should_include_for_unlisted_visibility(&public_tags, Some("工具")));
        assert!(should_include_for_unlisted_visibility(&searchable_tags, Some("工具")));
        assert!(!should_include_for_unlisted_visibility(&hidden_tags, Some("工具")));

        // 精确系统标签查询：供前端热更新构建本地索引
        assert!(should_include_for_unlisted_visibility(&searchable_tags, Some(UNLISTED_SEARCHABLE_TAG)));
        assert!(should_include_for_unlisted_visibility(&hidden_tags, Some(UNLISTED_HIDDEN_TAG)));
        assert!(is_system_visibility_tag(SYSTEM_NSFW_TAG));
        assert!(is_system_visibility_tag(SYSTEM_NSFW_NO_BLUR_TAG));
        assert!(should_include_for_unlisted_visibility(&hidden_tags, Some(SYSTEM_NSFW_NO_BLUR_TAG)));
        assert!(is_system_visibility_tag(UNLISTED_SEARCHABLE_TAG));
        assert!(is_system_visibility_tag(UNLISTED_HIDDEN_TAG));
        assert!(!is_system_visibility_tag("工具"));
    }

    #[test]
    fn exact_tag_filter_matches_public_tags_and_ignores_system_tags() {
        let requested = normalize_requested_tags(&[
            " 工具 ".to_string(),
            "Game".to_string(),
            UNLISTED_SEARCHABLE_TAG.to_string(),
            SYSTEM_NSFW_NO_BLUR_TAG.to_string(),
            "   ".to_string(),
        ]);
        assert_eq!(requested, vec!["工具".to_string(), "game".to_string()]);

        assert!(matches_any_requested_tag(&["工具".to_string()], &requested));
        assert!(matches_any_requested_tag(&["GAME".to_string()], &requested));
        assert!(!matches_any_requested_tag(&["效率工具".to_string()], &requested));
        assert!(!matches_any_requested_tag(
            &[UNLISTED_SEARCHABLE_TAG.to_string()],
            &requested
        ));

        let parsed: SearchConfig = serde_json::from_value(serde_json::json!({
            "sort": "time",
            "tags": ["工具"]
        }))
        .expect("SearchConfig with tags should deserialize");
        assert_eq!(parsed.tags, Some(vec!["工具".to_string()]));

        let legacy: SearchConfig = serde_json::from_value(serde_json::json!({
            "sort": "time"
        }))
        .expect("legacy SearchConfig without tags should deserialize");
        assert_eq!(legacy.tags, None);
    }
}
