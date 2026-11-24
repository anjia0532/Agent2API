//! 出网 TLS 指纹档位：决定某次转发用**哪种 ClientHello 形状**出去。
//!
//! ── 为什么需要这个模块 ──────────────────────────────────────
//! 上游（WorkBuddy 官方服务）对「客户端是不是官方桌面端」的判断不只看头与
//! 请求体，还看 **TLS 握手指纹**。网关默认出网走 reqwest + rustls，它的
//! ClientHello 与官方客户端的（Node/OpenSSL 形状）差得很远：实测 JA3 是
//! `201e7ece1741343150e709d385baf3de`，而官方客户端是
//! `71dc8c533dd919ae9f4963224a4ba8fd`：
//!
//! ```text
//! 771,4865-4866-4867-49199-49195-49200-49196-49191-52393-52392-49161-49171-49162-49172-156-157-47-53,
//! 0-23-65281-10-11-35-13-51-45-43,29-23-24,0
//! ```
//!
//! （第一段是 TLS 版本 + 密码套件，第二段是扩展类型顺序，第三段是椭圆曲线，
//! 第四段是 EC point formats。）
//!
//! rustls 不提供改这些的入口（扩展顺序、GREASE、密码套件的线上顺序都不可控），
//! 所以这一档改用 **wreq**（reqwest 的硬分叉，TLS 后端是 BoringSSL）—— 它把
//! ClientHello 的每一维都暴露成了 `TlsOptions` 的字段。
//!
//! ── 两种档位：手写标定 与 浏览器预设 ────────────────────────
//! 指纹是「冒充某个官方客户端」的手段，只对**确实在冒充**的家有意义。
//! 本模块因此是**白名单**形态：`from_provider_id` 不认识的 id 一律
//! [`TlsProfile::Off`]（= 原样走 reqwest + rustls，与改动前逐字等价）。
//!
//! 白名单里分两类：
//!   * [`TlsProfile::WorkBuddyOfficial`] —— 官方客户端是 **Node/OpenSSL**，
//!     `wreq-util` 没有这种形状，只能按实测 JA3 逐项手写（见下面的常量）；
//!   * [`TlsProfile::Chrome`] —— 官方客户端是 **浏览器 / Electron**（Chromium
//!     栈），直接取 `wreq-util` 的版本预设：TLS 与 h2 一起对齐，省掉手写。
//!
//! 判据不是「哪家被风控过」，而是**适配器有没有在冒充**：UA 已经自称成浏览器
//! 或官方客户端的，握手就必须跟着对上（issue #590 的根因）；UA 明写
//! `agent2api-*` 的家不开档位 —— 它们没在装，加上反而是新的矛盾。
//!
//! ── 与 hub 的 Go uTLS 桥对齐 ────────────────────────────────
//! 参照实现是 `workbuddy2api-hub` 的 `tools/wb-tls-bridge`（Go uTLS 的
//! `HelloCustom`）。下面每个字段都能在那里找到对应的一行：
//!
//! | 本模块 | Go 桥 |
//! | --- | --- |
//! | `cipher_list` | `officialCipherSuites`（18 个，顺序即线上顺序） |
//! | `curves_list` | `SupportedCurvesExtension`（X25519/P-256/P-384） |
//! | `sigalgs_list` | `officialSigAlgs`（9 个） |
//! | `extension_permutation` | `Extensions` 的声明顺序 |
//! | `grease_enabled(false)` | 桥里根本没有 GREASE 扩展 |
//! | `min/max_tls_version` | `TLSVersMin/TLSVersMax` |
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。构造失败一律返回
//! `None` / 退回上一档，由调用方（`egress::client_for_profile`）继续降级到
//! reqwest —— 指纹对不上是「被上游当成非官方客户端」，绝不该变成「网关起不来」。

use wreq::tls::{AlpnProtocol, ExtensionType, TlsOptions, TlsVersion};

use crate::server::core::providers::workbuddy::Region;

/// 出网指纹档位。
///
/// `Copy`：它要跟着 `TransportRequest` 走（那个结构每轮请求克隆一次），
/// 一个枚举两个变体，按值传递最省事。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TlsProfile {
    /// 不做任何指纹伪装：走 `egress::client_for` 的 reqwest + rustls 路径。
    ///
    /// 这是**默认值**，也是所有非 WorkBuddy 家的取值 —— 「不声明就是原行为」
    /// 是这条改动不波及 40 多家 provider 的根本保证。
    #[default]
    Off,
    /// 冒充 WorkBuddy 官方桌面端（Node/OpenSSL 形状的 ClientHello）。
    WorkBuddyOfficial,
    /// 冒充浏览器 / Electron 客户端：按 Chrome 主版本取 `wreq-util` 的预设
    /// （密码套件、扩展顺序、曲线、ALPN 一起对齐，h2 保留）。
    ///
    /// 装的是「Chrome 主版本」而不是「某个 provider」：同一版本号可以同时服务
    /// 多家，也便于将来按实测值收窄。版本取自各家的 `User-Agent`（适配器已经
    /// 自称的那个 Chrome 版本），UA 与 TLS 才不会互相打脸。
    Chrome(u16),
}

impl TlsProfile {
    /// provider id → 指纹档位（唯一的判定入口）。
    ///
    /// ── 判据：适配器有没有「自称成别的客户端」────────────────────
    /// 指纹只解决一件事：**让 UA 与 ClientHello 互相印证**。因此只有那些
    /// 适配器已经在冒充官方 / 浏览器 UA 的家才开档位 —— 把 UA 改成 Chrome
    /// 却用 rustls 握手，等于主动制造「UA 说自己是 Chrome、握手说自己是
    /// rustls」的矛盾信号（见 issue #590）。
    ///
    /// 反过来，那些 UA 明写 `agent2api-*` / 自家代理名的家（accio、atomcode、
    /// monkeycode、commandcode…）**不开**：它们本来就没在装官方客户端，加一层
    /// 浏览器指纹只是换一种不自洽。等哪天真的要去冒充，再连同 UA 一起改。
    ///
    /// 版本号来源见每条注释的 UA 原文；`wreq-util` 预设最高到 Chrome149，
    /// 更高的（orcaterm 155 / kimi-work 150）取 149。
    pub fn from_provider_id(provider_id: &str) -> TlsProfile {
        if Region::from_provider_id(provider_id).is_some() {
            return TlsProfile::WorkBuddyOfficial;
        }
        match provider_id {
            // ── UA 自称的 Chrome 版本即目标版本 ──────────────────────
            // UA: Chrome/147.0.0.0（桌面浏览器形态）
            "doubaowork" => TlsProfile::Chrome(147),
            // UA: Chrome/146.0.0.0
            "kuku" => TlsProfile::Chrome(146),
            // UA: Chrome/126.0.0.0（网页版同款）
            "ima" | "meoo" => TlsProfile::Chrome(126),
            // UA: Chrome/150.0.7871.250（Electron 43.7.7）—— 预设上限 149
            "kimi-work" => TlsProfile::Chrome(149),
            // UA: Chrome/155.0.0.0 —— 同上，取 149
            "orcaterm" => TlsProfile::Chrome(149),
            // ── 官方客户端是 Electron（Chromium 栈），UA 只暴露客户端版本 ──
            // lobsterai 的警告（issue #590）就是这一族：UA 是 `LobsterAI/0.1.0`，
            // 握手却是 rustls。具体 Chromium 版本没实测，先取当前主流版本；
            // 拿到官方安装包的实测值后再逐家收窄。
            "lobsterai" | "qoder" | "qoder-intl" | "trae" | "cline-free" | "cline-pass" => {
                TlsProfile::Chrome(145)
            }
            // 其余一律 Off：与引入指纹之前逐字等价。
            _ => TlsProfile::Off,
        }
    }

    /// 档位名（进日志 / 缓存键 / 单测断言用；**不要**本地化）。
    pub fn name(self) -> String {
        match self {
            TlsProfile::Off => "off".to_string(),
            TlsProfile::WorkBuddyOfficial => "workbuddy-official".to_string(),
            TlsProfile::Chrome(major) => format!("chrome-{major}"),
        }
    }

    /// 本档位的 wreq TLS 配置；`Off` 返回 `None`（= 该档位不走 wreq）。
    ///
    /// 返回的是**首选**配置（带 `sigalgs_list`）。`sigalgs_list` 是 BoringSSL
    /// 的 OpenSSL 风格字符串，拼错要等 `Client::build()` 才报错 —— 那种失败
    /// 会让整条 workbuddy 链路退回 rustls（JA3 对不上），所以调用方拿到 Err
    /// 时应当再用 [`Self::tls_options_without_sigalgs`] 试一次，见
    /// `egress::build_wreq_client` 的两级降级。
    ///
    /// 每次都现构造：`TlsOptions` 只是一组 `Cow` / 枚举字段的填充（真正的
    /// BoringSSL 上下文要到 `Client::build()` 才建），代价是几次内存分配。
    /// 不缓存是为了避免「进程级 OnceLock 里塞一个可能构造失败的半成品」。
    pub(crate) fn tls_options(self) -> Option<TlsOptions> {
        match self {
            TlsProfile::Off | TlsProfile::Chrome(_) => None,
            TlsProfile::WorkBuddyOfficial => Some(workbuddy_options(true)),
        }
    }

    /// 同 [`Self::tls_options`]，但**不带** `sigalgs_list`（降级档）。
    ///
    /// 只在首选档 `Client::build()` 失败时用：JA3 不含签名算法列表，去掉它
    /// 目标指纹仍然对得上（少一维 JA4/peetprint 的相似度，但比整条链路退回
    /// rustls 好得多）。`Off` 同样返回 `None`。
    pub(crate) fn tls_options_without_sigalgs(self) -> Option<TlsOptions> {
        match self {
            TlsProfile::Off | TlsProfile::Chrome(_) => None,
            TlsProfile::WorkBuddyOfficial => Some(workbuddy_options(false)),
        }
    }
}

/// Chrome 主版本 → `wreq-util` 预设（取「不超过它的最高一档」）。
///
/// 预设是有限集合（Chrome100…Chrome149，中间有跳号），所以不能直接按版本号
/// 命名变体；UA 里写 155 的（orcaterm）落到最高一档 149，比退回 rustls 近得多。
///
/// 用预设而不是手写 `TlsOptions` 的理由：一条 Chrome 指纹不只有密码套件与
/// 扩展顺序，还包括 h2 的 SETTINGS、伪头顺序与 ALPN —— 手写只能对上 JA3 那
/// 几维，`wreq-util` 是整套（同一作者维护，跟着 Chrome 发版更新）。
pub fn chrome_profile(major: u16) -> wreq_util::Profile {
    use wreq_util::Emulation;
    const PRESETS: &[(u16, wreq_util::Profile)] = &[
        (100, Emulation::Chrome100),
        (101, Emulation::Chrome101),
        (104, Emulation::Chrome104),
        (105, Emulation::Chrome105),
        (106, Emulation::Chrome106),
        (107, Emulation::Chrome107),
        (108, Emulation::Chrome108),
        (109, Emulation::Chrome109),
        (110, Emulation::Chrome110),
        (114, Emulation::Chrome114),
        (116, Emulation::Chrome116),
        (117, Emulation::Chrome117),
        (118, Emulation::Chrome118),
        (119, Emulation::Chrome119),
        (120, Emulation::Chrome120),
        (123, Emulation::Chrome123),
        (124, Emulation::Chrome124),
        (126, Emulation::Chrome126),
        (127, Emulation::Chrome127),
        (128, Emulation::Chrome128),
        (129, Emulation::Chrome129),
        (130, Emulation::Chrome130),
        (131, Emulation::Chrome131),
        (132, Emulation::Chrome132),
        (133, Emulation::Chrome133),
        (134, Emulation::Chrome134),
        (135, Emulation::Chrome135),
        (136, Emulation::Chrome136),
        (137, Emulation::Chrome137),
        (138, Emulation::Chrome138),
        (139, Emulation::Chrome139),
        (140, Emulation::Chrome140),
        (141, Emulation::Chrome141),
        (142, Emulation::Chrome142),
        (143, Emulation::Chrome143),
        (144, Emulation::Chrome144),
        (145, Emulation::Chrome145),
        (146, Emulation::Chrome146),
        (147, Emulation::Chrome147),
        (148, Emulation::Chrome148),
        (149, Emulation::Chrome149),
    ];
    PRESETS
        .iter()
        .rev()
        .find(|(version, _)| *version <= major)
        .map(|(_, profile)| *profile)
        .unwrap_or(Emulation::Chrome100)
}

/// WorkBuddy 官方桌面端的 ClientHello 形状。
///
/// ── 密码套件（顺序即线上顺序，18 个）────────────────────────
/// 前三个是 TLS 1.3 的（`4865/4866/4867`），其余是 TLS 1.2 的。注意 BoringSSL
/// 默认会把 TLS 1.3 的三个套件按**自己的顺序**重排 —— 这里的顺序恰好就是它
/// 的默认顺序，所以不必开 `preserve_tls13_cipher_list`（那个开关会改变
/// `SSL_CTX` 的内部行为，能不开就不开）。
///
/// ── 为什么用 OpenSSL 名字而不是数字 ──────────────────────────
/// `wreq` 的 `cipher_list` / `curves_list` / `sigalgs_list` 收的都是
/// **OpenSSL 风格字符串**（底层是 `SSL_CTX_set_cipher_list` 那一家族的
/// mini-language），数字数组不是它的接口。名字与 Go 桥的数字一一对应：
///
/// | Go 桥 | OpenSSL 名 |
/// | --- | --- |
/// | 4865 | TLS_AES_128_GCM_SHA256 |
/// | …（见下） | … |
///
/// ── 扩展顺序（`extension_permutation`）──────────────────────
/// 这里只**排序**、不增删：没列进去的扩展会被追加到末尾。目标 JA3 的第二段
/// 恰好是这 10 个，一个不多一个不少 —— 所以下面必须与它逐项对齐：
///
/// ```text
/// 0     SNI
/// 23    extended_master_secret
/// 65281 renegotiation_info
/// 10    supported_groups
/// 11    ec_point_formats
/// 35    session_ticket
/// 13    signature_algorithms
/// 51    key_share
/// 45    psk_key_exchange_modes
/// 43    supported_versions
/// ```
///
/// ── ★ 空 ALPN 是**必需**的，也是本档位的代价 ─────────────────
/// 目标 JA3 里**没有**扩展 16（ALPN）与 21（padding）。实测：只要 ALPN 非空
/// （默认的 `h2 + http/1.1`，或者只给 `http/1.1`），BoringSSL 就会多发这两个
/// 扩展，JA3 立刻对不上。因此这里显式给一个**空** ALPN 列表。
///
/// 代价：上游只能协商 **HTTP/1.1**（没有 h2）。这是为对齐指纹付的必要代价 ——
/// 对话链路是 SSE 长流，h1.1 的分块传输完全够用（每个请求一条连接，连接池
/// 复用照常），但「多路复用」这一项确实没有了。将来若上游开始按 HTTP/2
/// 指纹（Akamai）判定，那要另开一档重新标定，不能只把 ALPN 加回来。
///
/// ── 其余开关 ────────────────────────────────────────────────
/// * `grease_enabled(false)`：GREASE 会插入随机扩展（JA3 里表现为 `0-…`），
///   目标指纹里没有，必须关；
/// * `session_ticket(true)` / `renegotiation(true)` / `psk_dhe_ke(true)`：
///   目标指纹里有 35 / 65281 / 45 这三个扩展，BoringSSL 的默认值恰好都是
///   true，这里**显式**写出来是为了让「为什么是这个值」留在代码里，不依赖
///   上游 crate 的默认值（它们改一次默认就会静默改掉我们的指纹）；
/// * `min/max_tls_version`：TLS 1.2–1.3（与 Go 桥的 `TLSVersMin/Max` 一致）。
///
/// `with_sigalgs` 为假时不设 `sigalgs_list`（降级档，见
/// [`TlsProfile::tls_options_without_sigalgs`]）。
fn workbuddy_options(with_sigalgs: bool) -> TlsOptions {
    // TLS 1.3 三件套在前，其后是 TLS 1.2 的 15 个（顺序 = 线上顺序）
    const CIPHERS: &str =
        "TLS_AES_128_GCM_SHA256:TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:\
ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:\
ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:\
ECDHE-RSA-AES128-SHA256:\
ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:\
ECDHE-ECDSA-AES128-SHA:ECDHE-RSA-AES128-SHA:\
ECDHE-ECDSA-AES256-SHA:ECDHE-RSA-AES256-SHA:\
AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA:AES256-SHA";
    // 29-23-24（X25519 / P-256 / P-384），顺序即 JA3 第三段
    const CURVES: &str = "X25519:P-256:P-384";
    // 1027-2052-1025-1283-2053-1281-2054-1537-513，与 Go 桥 officialSigAlgs 同序。
    // JA3 不含这一段（JA4 / peetprint 含），设它只为让其它指纹维度也贴近官方端。
    const SIGALGS: &str = "ecdsa_secp256r1_sha256:rsa_pss_rsae_sha256:rsa_pkcs1_sha256:\
ecdsa_secp521r1_sha512:rsa_pss_rsae_sha384:rsa_pkcs1_sha384:\
rsa_pss_rsae_sha512:rsa_pkcs1_sha512:rsa_pkcs1_sha1";

    let builder = TlsOptions::builder()
        .min_tls_version(TlsVersion::TLS_1_2)
        .max_tls_version(TlsVersion::TLS_1_3)
        // GREASE 会往扩展列表里插随机值，目标 JA3 里没有 —— 必须关
        .grease_enabled(false)
        // 下面三个都是 BoringSSL 的默认值，显式写出来是为了锁住指纹（见函数说明）
        .session_ticket(true)
        .renegotiation(true)
        .psk_dhe_ke(true)
        .cipher_list(CIPHERS)
        .curves_list(CURVES)
        // ★ 空 ALPN：去掉扩展 16 / 21，代价是只能协商 HTTP/1.1（见函数说明）
        .alpn_protocols(Vec::<AlpnProtocol>::new())
        .extension_permutation(vec![
            ExtensionType::SERVER_NAME,
            ExtensionType::EXTENDED_MASTER_SECRET,
            ExtensionType::RENEGOTIATE,
            ExtensionType::SUPPORTED_GROUPS,
            ExtensionType::EC_POINT_FORMATS,
            ExtensionType::SESSION_TICKET,
            ExtensionType::SIGNATURE_ALGORITHMS,
            ExtensionType::KEY_SHARE,
            ExtensionType::PSK_KEY_EXCHANGE_MODES,
            ExtensionType::SUPPORTED_VERSIONS,
        ]);

    if with_sigalgs {
        builder.sigalgs_list(SIGALGS).build()
    } else {
        builder.build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 档位名是进日志 / 缓存键的字面量，改动等于改缓存语义 —— 钉住它。
    #[test]
    fn profile_names_are_stable() {
        assert_eq!("off", TlsProfile::Off.name());
        assert_eq!("workbuddy-official", TlsProfile::WorkBuddyOfficial.name());
        // 默认档必须是 Off：所有没显式声明指纹的家都靠这条默认值保持原行为
        assert_eq!(TlsProfile::Off, TlsProfile::default());
    }

    /// `from_provider_id` 的双向正确性：每个 workbuddy 地区的 id 都必须命中，
    /// 且命中之后 `Region` 能把它解析回来（防「映射写歪了一格」）。
    #[test]
    fn workbuddy_regions_map_both_ways() {
        for region in Region::ALL {
            let provider_id = region.provider_id();
            let profile = TlsProfile::from_provider_id(provider_id);
            assert_eq!(
                TlsProfile::WorkBuddyOfficial,
                profile,
                "{provider_id} 应命中 WorkBuddy 档"
            );
            // 双向：命中的 id 必须能被 Region 解析回同一个地区
            assert_eq!(
                Some(region),
                Region::from_provider_id(provider_id),
                "{provider_id} 双向解析不一致"
            );
        }
        // 两个 id 都在（写死字面量：`Region::ALL` 漏一家时这条会先炸）
        assert_eq!(
            TlsProfile::WorkBuddyOfficial,
            TlsProfile::from_provider_id("workbuddy")
        );
        assert_eq!(
            TlsProfile::WorkBuddyOfficial,
            TlsProfile::from_provider_id("workbuddy-intl")
        );
    }

    /// 其余一切 id（含大小写变形、空串、前缀相近的）都必须落到 `Off` ——
    /// 这是「不波及别家 provider」的判据。
    ///
    /// 注意：进了 [`TlsProfile::for_provider`] 白名单的家（qoder / trae / cline
    /// 等）不在这张表里，它们由 `chrome_providers_map_to_presets` 单独钉住。
    #[test]
    fn every_other_provider_stays_off() {
        for provider_id in [
            "",
            "zcode",
            "antigravity",
            "codearts",
            // UA 明写 `agent2api-*` / 自家代理名：本来就没在装官方客户端，
            // 加一层浏览器指纹只是换一种不自洽（见 from_provider_id 的说明）
            "accio",
            "atomcode",
            "monkeycode",
            "commandcode",
            "custom",
            // 大小写变形不是我们的 id（id 是全小写的字面量）
            "WorkBuddy",
            "WORKBUDDY-INTL",
            // 前缀 / 后缀相近但不是
            "workbuddy-intl-x",
            "workbuddyx",
            "x-workbuddy",
            // 带 -intl 后缀但不是我们登记过的 id
            "kimi-work-intl",
        ] {
            assert_eq!(
                TlsProfile::Off,
                TlsProfile::from_provider_id(provider_id),
                "{provider_id} 不该命中任何指纹档"
            );
        }
    }

    /// Chrome 档的映射表：版本取自各家适配器**已经自称**的 UA 版本。
    ///
    /// 改这张表之前先回去看那家的 `USER_AGENT` 常量 —— UA 版本与 TLS 版本
    /// 差得越远，「UA 与握手互相印证」这个前提就越弱。
    #[test]
    fn chrome_providers_map_to_presets() {
        // UA 里直接写了 Chrome 版本的
        assert_eq!(TlsProfile::Chrome(147), TlsProfile::from_provider_id("doubaowork"));
        assert_eq!(TlsProfile::Chrome(146), TlsProfile::from_provider_id("kuku"));
        assert_eq!(TlsProfile::Chrome(126), TlsProfile::from_provider_id("ima"));
        assert_eq!(TlsProfile::Chrome(126), TlsProfile::from_provider_id("meoo"));
        // UA 写 150 / 155，预设上限 149
        assert_eq!(TlsProfile::Chrome(149), TlsProfile::from_provider_id("kimi-work"));
        assert_eq!(TlsProfile::Chrome(149), TlsProfile::from_provider_id("orcaterm"));
        // 官方客户端是 Electron（Chromium 栈），Chromium 版本未实测
        for id in ["lobsterai", "qoder", "qoder-intl", "trae", "cline-free", "cline-pass"] {
            assert_eq!(TlsProfile::Chrome(145), TlsProfile::from_provider_id(id), "{id}");
        }
        // Chrome 档不吃手写 TlsOptions（走 wreq-util 预设）
        assert!(TlsProfile::Chrome(147).tls_options().is_none());
        assert!(TlsProfile::Chrome(147).tls_options_without_sigalgs().is_none());
    }

    /// 版本 → 预设的「取不超过它的最高一档」规则：跳号与超上限都不能退化成默认。
    #[test]
    fn chrome_preset_lookup_never_falls_back_to_oldest() {
        // 162 没有预设，应落到 149 而不是 100
        assert_eq!(
            crate::server::core::tls_profile::chrome_profile(162),
            crate::server::core::tls_profile::chrome_profile(149)
        );
        // 跳号（125 没有）取 124
        assert_eq!(
            crate::server::core::tls_profile::chrome_profile(125),
            crate::server::core::tls_profile::chrome_profile(124)
        );
        // 下限：比 100 还小时也只退到最老一档，不 panic
        assert_eq!(
            crate::server::core::tls_profile::chrome_profile(90),
            crate::server::core::tls_profile::chrome_profile(100)
        );
    }

    /// `Off` 档不给 wreq 配置（调用方据此走原来的 reqwest 路径）。
    #[test]
    fn off_profile_has_no_wreq_options() {
        assert!(TlsProfile::Off.tls_options().is_none());
        assert!(TlsProfile::Off.tls_options_without_sigalgs().is_none());
    }

    /// 官方档的两个配置都在，且**逐项**对得上目标 JA3 —— 这里是「指纹规格」
    /// 的落点：改任何一个常量都该先改这条用例。
    #[test]
    fn workbuddy_profile_matches_target_fingerprint() {
        let options = TlsProfile::WorkBuddyOfficial
            .tls_options()
            .expect("官方档必须给出 wreq 配置");
        // 密码套件：18 个，顺序即线上顺序
        let ciphers = options.cipher_list.as_deref().unwrap_or_default();
        let ciphers: Vec<&str> = ciphers.split(':').collect();
        assert_eq!(18, ciphers.len(), "密码套件个数与目标 JA3 不符");
        assert_eq!(
            vec![
                "TLS_AES_128_GCM_SHA256",
                "TLS_AES_256_GCM_SHA384",
                "TLS_CHACHA20_POLY1305_SHA256",
            ],
            ciphers[..3].to_vec(),
            "TLS 1.3 三件套必须在最前"
        );
        assert_eq!("AES256-SHA", ciphers[17], "末尾应为 AES256-SHA（53）");
        // 曲线：29-23-24
        assert_eq!(
            "X25519:P-256:P-384",
            options.curves_list.as_deref().unwrap_or_default()
        );
        // 扩展顺序：目标 JA3 第二段的 10 项，逐项对齐
        let permutation: Vec<ExtensionType> = options
            .extension_permutation
            .as_deref()
            .unwrap_or_default()
            .to_vec();
        assert_eq!(
            vec![
                ExtensionType::SERVER_NAME,
                ExtensionType::EXTENDED_MASTER_SECRET,
                ExtensionType::RENEGOTIATE,
                ExtensionType::SUPPORTED_GROUPS,
                ExtensionType::EC_POINT_FORMATS,
                ExtensionType::SESSION_TICKET,
                ExtensionType::SIGNATURE_ALGORITHMS,
                ExtensionType::KEY_SHARE,
                ExtensionType::PSK_KEY_EXCHANGE_MODES,
                ExtensionType::SUPPORTED_VERSIONS,
            ],
            permutation
        );
        // 空 ALPN：少这两个扩展 JA3 才对得上（见 workbuddy_options 的说明）
        assert_eq!(
            Some(0),
            options.alpn_protocols.as_deref().map(<[_]>::len),
            "ALPN 必须为空列表（不是 None —— None 会退回 wreq 的默认 h2+http/1.1）"
        );
        assert_eq!(Some(false), options.grease_enabled);
        assert!(options.session_ticket);
        assert!(options.renegotiation);
        assert!(options.psk_dhe_ke);
        assert_eq!(Some(TlsVersion::TLS_1_2), options.min_tls_version);
        assert_eq!(Some(TlsVersion::TLS_1_3), options.max_tls_version);
        // 首选档带签名算法，降级档不带
        assert!(options.sigalgs_list.is_some());
        let fallback = TlsProfile::WorkBuddyOfficial
            .tls_options_without_sigalgs()
            .expect("降级档也必须给出配置");
        assert!(fallback.sigalgs_list.is_none());
        // 降级只该少这一项，其余指纹维度不变
        assert_eq!(options.cipher_list, fallback.cipher_list);
        assert_eq!(options.curves_list, fallback.curves_list);
        assert_eq!(
            options.extension_permutation,
            fallback.extension_permutation
        );
    }
}
