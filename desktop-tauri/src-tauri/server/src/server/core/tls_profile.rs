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
//! ── 为什么只有 WorkBuddy 一家用 ─────────────────────────────
//! 指纹是「冒充某个官方客户端」的手段，只对**确实在冒充**的那家有意义。
//! 别家的上游不查这个（或者查的是另一套指纹），套上反而多一层失败面。
//! 因此本模块是**白名单**形态：只有 `from_provider_id` 认得的 id 才返回
//! [`TlsProfile::WorkBuddyOfficial`]，其余一律 [`TlsProfile::Off`]（= 原样走
//! reqwest + rustls，与改动前逐字等价）。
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
}

impl TlsProfile {
    /// provider id → 指纹档位（唯一的判定入口）。
    ///
    /// 判定复用 `core::providers::workbuddy::Region`（那一处已经是「workbuddy
    /// 系有哪两个 id」的唯一真相：`workbuddy` / `workbuddy-intl`），本模块不
    /// 自己再抄一份字符串 —— 将来加第三个地区，这里自动跟上。
    pub fn from_provider_id(provider_id: &str) -> TlsProfile {
        match Region::from_provider_id(provider_id) {
            Some(_) => TlsProfile::WorkBuddyOfficial,
            None => TlsProfile::Off,
        }
    }

    /// 档位名（进日志 / 缓存键 / 单测断言用；**不要**本地化）。
    pub fn name(self) -> &'static str {
        match self {
            TlsProfile::Off => "off",
            TlsProfile::WorkBuddyOfficial => "workbuddy-official",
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
            TlsProfile::Off => None,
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
            TlsProfile::Off => None,
            TlsProfile::WorkBuddyOfficial => Some(workbuddy_options(false)),
        }
    }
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
    #[test]
    fn every_other_provider_stays_off() {
        for provider_id in [
            "",
            "zcode",
            "qoder",
            "antigravity",
            "codearts",
            "trae",
            "cline",
            "custom",
            // 大小写变形不是我们的 id（id 是全小写的字面量）
            "WorkBuddy",
            "WORKBUDDY-INTL",
            // 前缀 / 后缀相近但不是
            "workbuddy-intl-x",
            "workbuddyx",
            "x-workbuddy",
        ] {
            assert_eq!(
                TlsProfile::Off,
                TlsProfile::from_provider_id(provider_id),
                "{provider_id} 不该命中 WorkBuddy 档"
            );
        }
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
