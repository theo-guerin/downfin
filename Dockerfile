# syntax=docker/dockerfile:1
FROM --platform=$BUILDPLATFORM rust:1.100.1-trixie AS build
ARG TARGETARCH
WORKDIR /build

# The official command-line release includes RAR decoders on both platforms.
RUN set -eux; \
    case "$TARGETARCH" in \
        amd64) archive=7z2606-linux-x64.tar.xz; checksum=2b539cf067b2ad48e1baa5093dbaa8818b73542d1222a0ffde9dc5f2922ea62e ;; \
        arm64) archive=7z2606-linux-arm64.tar.xz; checksum=edcc408aacce77da5223728f2eceb5e9f6dc713b8a9df934ad21e2a7f7560627 ;; \
        *) echo "Unsupported image architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    mkdir -p /out; \
    curl --fail --show-error --location --retry 3 "https://github.com/ip7z/7zip/releases/download/26.06/$archive" -o "/tmp/$archive"; \
    echo "$checksum  /tmp/$archive" | sha256sum --check; \
    tar -xJf "/tmp/$archive" -C /out 7zz License.txt; \
    rm "/tmp/$archive"

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY migrations ./migrations
COPY templates ./templates
COPY static ./static

# Build natively on each platform, or cross-compile in the builder image.
# No cross-compilation tools need to be installed on the development host.
RUN set -eux; \
    case "$TARGETARCH" in \
        amd64) target=x86_64-unknown-linux-gnu; cc_package=gcc-x86-64-linux-gnu; cxx_package=g++-x86-64-linux-gnu; libc_package=libc6-dev-amd64-cross; \
            export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc CXX_x86_64_unknown_linux_gnu=x86_64-linux-gnu-g++ ;; \
        arm64) target=aarch64-unknown-linux-gnu; cc_package=gcc-aarch64-linux-gnu; cxx_package=g++-aarch64-linux-gnu; libc_package=libc6-dev-arm64-cross; \
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ ;; \
        *) exit 1 ;; \
    esac; \
    if [ "$(rustc -vV | sed -n 's/^host: //p')" != "$target" ]; then \
        apt-get update; \
        apt-get install -y --no-install-recommends "$cc_package" "$cxx_package" "$libc_package"; \
        rm -rf /var/lib/apt/lists/*; \
        rustup target add "$target"; \
    fi; \
    cargo build --release --locked --target "$target"; \
    install -m 0755 "target/$target/release/downfin" /out/downfin

FROM debian:trixie-slim
RUN set -eux; \
    apt-get update; \
    apt-get upgrade -y; \
    apt-get install -y --no-install-recommends ca-certificates libstdc++6; \
    rm -rf /var/lib/apt/lists/*; \
    groupadd --gid 1000 downfin; \
    useradd --uid 1000 --gid 1000 --no-create-home --shell /usr/sbin/nologin downfin; \
    install -d -m 0750 -o 1000 -g 1000 /data /staging /media/downloads /media/movies /media/series; \
    mkdir -p /usr/share/doc/downfin/7zip

COPY --from=build /out/downfin /usr/local/bin/downfin
COPY --from=build /out/7zz /usr/local/bin/7zz
COPY --from=build /out/License.txt /usr/share/doc/downfin/7zip/License.txt
COPY static/htmx-LICENSE.txt /usr/share/doc/downfin/htmx-LICENSE.txt
USER 1000:1000
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/downfin"]
