# syntax=docker/dockerfile:1
# Agent2API headless 网关镜像（多阶段构建，amd64 + arm64）
#
# ── 为什么只构建 server crate ────────────────────────────────
# 仓库里有两个 crate：桌面端（tauri，Linux 下要 webkit2gtk 一整套系统库）
# 与网关本体（server/，无 GUI 依赖）。容器里只需要网关本体 ——
# `cargo build -p agent2api-server` 明确只编它。
#
# ── 多架构：Rust 原生交叉编译 ────────────────────────────────
# builder 固定跑在构建机的原生架构（$BUILDPLATFORM）：buildx 构建 arm64
# 时 Rust 不进 QEMU（会慢几十倍），而是 rustup 加一个 aarch64 target
# + 装 aarch64 的 C 工具链交叉编译。本仓库大部分转发链路走 rustls（纯 Rust），
# 但 WorkBuddy 一家的出网是 BoringSSL（见 builder 阶段开头的说明），
# 所以 C/汇编交叉工具链不止 rusqlite bundled 的 SQLite 与 ring 在用。
#
# ── 依赖缓存层 ──────────────────────────────────────────────
# 先用空的 lib/bin 桩把全部依赖编一遍（首次几分钟），之后只改源码重新
# 构建时这一层全部命中缓存。COPY 会保留源文件 mtime —— 它们早于桩层的
# 编译时刻，cargo 的增量判断会误判「没变」而跳过重编，所以真源码层先
# find touch 再编。

FROM --platform=$BUILDPLATFORM rust:1-bookworm AS builder
WORKDIR /build
# BoringSSL 的构建依赖（WorkBuddy 的 TLS 指纹伪装引入）。
# server 依赖 wreq（reqwest 的硬分叉，TLS 后端换成 BoringSSL），它经 btls-sys
# 用 cmake 现场编译一份 BoringSSL，并用 bindgen 生成绑定。构建机上必须有：
#   cmake                -- btls-sys 的 build.rs 直接找它（缺了报 is cmake not installed）
#   clang + libclang-dev -- bindgen 要它（缺了报 Unable to find libclang）
#   nasm                 -- BoringSSL 在 x86_64 上的汇编（arm64 不用）
#   pkg-config/build-essential -- 常规 C/C++ 工具链
# 少任何一个，镜像构建都会在依赖编译阶段失败，而且是在拉完几百个 crate
# 之后才炸，代价很高。
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        cmake nasm clang libclang-dev pkg-config build-essential \
    && rm -rf /var/lib/apt/lists/*

# 可选：容器内 cargo 拉取 crates.io 走宿主代理（按需传入，默认不用）：
#   docker build --build-arg HTTP_PROXY=http://host.docker.internal:7890 \
#                --build-arg HTTPS_PROXY=http://host.docker.internal:7890 .
ARG HTTP_PROXY=""
ARG HTTPS_PROXY=""

# TARGETARCH 由 buildx/BuildKit 自动注入：amd64 / arm64。注意它是预置 ARG，
# 只在 FROM 行可用；阶段内的 RUN 要用必须在此重新声明，否则恒为空串 ——
# arm64 分支永远不会命中，交叉编译退化成原生 amd64 编译，arm64 镜像里
# 装进 amd64 二进制（v2.7.1 及之前线上镜像的 bug 根因）。
ARG TARGETARCH
ARG BUILDARCH
# 保留现有 amd64 → arm64 主链；arm64 构建机可原生出 arm64，不伪装成 amd64。
RUN case "$BUILDARCH/$TARGETARCH" in \
        amd64/amd64|amd64/arm64|arm64/arm64) ;; \
        *) printf '%s\n' "Rust 构建只支持 amd64 → amd64/arm64 或 arm64 → arm64，实际 $BUILDARCH → $TARGETARCH" >&2; exit 1 ;; \
    esac
# arm64 需要 aarch64 的 C 工具链与 glibc 开发头文件（rusqlite bundled 的
# SQLite、ring 的 C/汇编源码用）。注意 libc6-dev-arm64-cross 只是
# gcc-aarch64-linux-gnu 的 Recommends，--no-install-recommends 下必须显式
# 列出，否则交叉编译 C 代码时会捡宿主的 /usr/include 头文件报错。
RUN if [ "$TARGETARCH" = "arm64" ]; then \
        rustup target add aarch64-unknown-linux-gnu \
        && apt-get update \
        && apt-get install -y --no-install-recommends \
            gcc-aarch64-linux-gnu g++-aarch64-linux-gnu libc6-dev-arm64-cross \
        && rm -rf /var/lib/apt/lists/*; \
    fi
# cc / cargo 按这两个变量找交叉工具（只在 arm64 构建时生效；amd64 原生用默认值）
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++

# 统一构建脚本：amd64 原生 / arm64 交叉，产物统一归位到 /build/agent2api-server
#（COPY --from 无法条件分支，所以在这里收拢路径）
RUN { echo '#!/bin/sh -e'; \
      echo 'cd /build/src-tauri'; \
      echo 'if [ "$TARGETARCH" = "arm64" ]; then'; \
      echo '  cargo build --locked --release -p agent2api-server --target aarch64-unknown-linux-gnu --target-dir /build/target'; \
      echo '  cp /build/target/aarch64-unknown-linux-gnu/release/agent2api-server /build/agent2api-server'; \
      echo 'else'; \
      echo '  cargo build --locked --release -p agent2api-server --target-dir /build/target'; \
      echo '  cp /build/target/release/agent2api-server /build/agent2api-server'; \
      echo 'fi'; \
    } > /build/cargo-build.sh && chmod +x /build/cargo-build.sh

COPY desktop-tauri/src-tauri/Cargo.toml desktop-tauri/src-tauri/Cargo.lock src-tauri/
# 与桌面端共用 CPU 基线，配置变化也必须使依赖缓存失效。
COPY desktop-tauri/src-tauri/.cargo/config.toml src-tauri/.cargo/config.toml
COPY desktop-tauri/src-tauri/server/Cargo.toml src-tauri/server/
RUN mkdir -p src-tauri/server/src/bin src-tauri/src \
    && echo "" > src-tauri/server/src/lib.rs \
    && echo "fn main() {}" > src-tauri/server/src/bin/agent2api-server.rs \
    && echo "" > src-tauri/src/lib.rs \
    && echo "fn main() {}" > src-tauri/src/main.rs
# 整棵依赖树编一遍，命中后成为之后每次构建的缓存底座。
RUN /build/cargo-build.sh

COPY desktop-tauri/src-tauri/server/src src-tauri/server/src
COPY desktop-tauri/src-tauri/server/build.rs src-tauri/server/
# ── 为什么构建阶段也要 ui/ ──────────────────────────────────
# `server/src/server/api/plugin_theme.rs` 用 `include_str!` /
# `include_bytes!` 把几份静态资源编进二进制（宿主设计令牌、组件库产物、
# 提供商图标），路径是相对该源码文件往上五层 —— 即 `desktop-tauri/ui/`。
# 只 COPY `server/src` 时那些文件不存在，编译直接失败：
#   error: couldn't read `.../ui/css/tokens.css`: No such file or directory
#
# 放在这一层而不是桩依赖层：这些文件与源码一起变，缓存失效的时机一致；
# 放进桩层会让「只改了一行 Rust」也把整棵依赖树重编一遍。
COPY desktop-tauri/ui ui
RUN cd src-tauri \
    && find server/src -type f -exec touch {} + \
    && touch server/build.rs \
    && /build/cargo-build.sh

# ── 服务端更新包（CI 的 linux-server job 用它出 Release 资产）──────
# 容器内「一键更新」下载的就是这个阶段导出的东西（见
# desktop-tauri/src-tauri/server/src/server/core/update/selfupdate.rs）：
# 根下两个条目 —— 可执行文件 + ui/ 目录，面板解包后原地替换。
#
#   docker buildx build --platform linux/amd64 --target bundle \
#     --output type=local,dest=out .
#
# 这一阶段是 FROM scratch 且只有 COPY、没有 RUN，所以交叉构建 arm64 时
# 不会进 QEMU：编译仍由上面那个 $BUILDPLATFORM 的 builder 完成（原生 amd64
# + aarch64 工具链交叉），这里只是把产物取出来。
#
# ★ 位置：必须排在运行时阶段**之前**。`docker build` / `docker compose build`
#   不带 --target 时取**最后一个**阶段作为镜像 —— 把它放最后会让镜像变成
#   这个空的 scratch 阶段。
#
# ★ 不变量：本阶段必须保持 bookworm 世代（builder 现为 rust:1-bookworm）。
#   运行时镜像是 debian:bookworm-slim（glibc 2.36），而更新是「旧容器装新
#   包」—— 只要包始终按不高于运行时的 glibc 构建就成立（glibc 向前兼容）。
#   将来运行时基础镜像换代时，这里要么继续钉在旧世代构建，要么整体改
#   musl 静态（那样就与发行版彻底解耦），不要跟着运行时一起换代。
FROM scratch AS bundle
COPY --from=builder /build/agent2api-server /bundle/agent2api-server
COPY desktop-tauri/ui /bundle/ui
COPY LICENSE /bundle/LICENSE
COPY licenses/ /bundle/licenses/

# ── Bun 运行时（Magpie 脚本插件用）────────────────────────────
# Kimi Work / TeleAgent / ima-auth 这类脚本插件首次启用都要过 `bun::ensure()`；
# 内网与容器常常连不上 agent2api.dev（实测 36 MB 的包 180 秒只下来 64 KB），
# 于是永久卡在「正在下载 Bun 运行时」。这里在构建期下载官方包、按
# `script/bun.rs` 里的 sha256 校验后放进镜像固定路径 `/opt/agent2api-runtimes`，
# 运行时优先命中它，不再按需下载。
#
# arm64 官方源当前没有对应资产（下载 404）：此时打印警告并跳过预置，
# 运行时会回落到配置目录的按需下载（那是上游资源缺口，不是本阶段吞掉错误）。
FROM debian:bookworm-slim AS bun
ARG TARGETARCH
ARG HTTP_PROXY=""
ARG HTTPS_PROXY=""
RUN set -u; \
    case "$TARGETARCH" in \
        amd64) target=bun-linux-x64-baseline; sha=c678040f14fe0440eb839d37cbd0ce4c051a32da72806ac97de6a6aab6bf728f ;; \
        arm64) target=bun-linux-arm64;       sha=54328bbc2d9c8e0c9f892c544d66c57a83b84139e34909e5ee81758f1ac8fda7 ;; \
        *) echo "no Bun runtime asset for $TARGETARCH; skipped" >&2; exit 0 ;; \
    esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends curl unzip ca-certificates; \
    mkdir -p "/opt/agent2api-runtimes/bun/1.4.2/$target"; \
    if curl -fsSL --retry 3 --max-time 600 -o /tmp/bun.zip \
         "https://agent2api.dev/downloads/runtimes/bun/1.4.2/$target.zip"; then \
        echo "$sha  /tmp/bun.zip" | sha256sum -c -; \
        unzip -p /tmp/bun.zip "$target/bun" > "/opt/agent2api-runtimes/bun/1.4.2/$target/bun"; \
        chmod 755 "/opt/agent2api-runtimes/bun/1.4.2/$target/bun"; \
        rm -f /tmp/bun.zip; \
    else \
        echo "warning: Bun $target 下载失败，镜像不预置；运行时将回落到按需下载" >&2; \
        rm -f /tmp/bun.zip; \
    fi; \
    rm -rf /var/lib/apt/lists/*

# ── 运行时 ──────────────────────────────────────────────────
# bookworm-slim + ca-certificates（出站 HTTPS）+ curl（HEALTHCHECK）。
# 网关链的是 rustls（纯 Rust），运行时没有任何额外的共享库要求。
FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/agent2api-server /usr/local/bin/agent2api-server
COPY --from=bun /opt/agent2api-runtimes /opt/agent2api-runtimes
COPY desktop-tauri/ui /app/ui
COPY LICENSE /app/LICENSE
COPY licenses/ /app/licenses/

# 容器内的默认形态：全网卡监听 + 数据落卷 + 自托管面板。
# 鉴权：面板需要管理员（登录页注册或 env 预置）；未配置任何 API Key 时
# /v1/* 处于 fail-closed（登录面板创建第一把后自动恢复）。
# AGENT2API_CAPTCHA_ENABLED：登录页人机验证组件环境变量，默认为1开启，0为关闭。
# AGENT2API_SELF_UPDATE：允许面板在容器内原地更新 —— 校验 sha256 后替换
# /usr/local/bin 下的可执行文件与 /app/ui 下的界面文件，再让进程优雅退出、
# 由 restart 策略拉起**同一个容器**（可写层保留，刚换上去的版本随之生效）。
# 容器以 root 运行、可写层可写，这条路才成立；裸机 / systemd 部署不要设这个
# 变量（那里退出进程等于把服务停掉，见 core/update/selfupdate.rs 的模块头）。
# 想关掉容器内的更新入口（例如自行管理镜像版本），把它设成 0 即可。
ENV AGENT2API_HOST=0.0.0.0 \
    AGENT2API_PROXY_HOME=/data \
    AGENT2API_UI_DIR=/app/ui \
    AGENT2API_CAPTCHA_ENABLED=1 \
    AGENT2API_SELF_UPDATE=1
VOLUME ["/data"]
EXPOSE 3065
WORKDIR /app
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${AGENT2API_PROXY_PORT:-3065}/health" || exit 1
ENTRYPOINT ["/usr/local/bin/agent2api-server"]
