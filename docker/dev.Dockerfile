# Development image: every cargo command runs in here, see ../dev.
FROM rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl git musl-tools \
 && rm -rf /var/lib/apt/lists/*

RUN rustup component add rustfmt clippy llvm-tools \
 && rustup target add x86_64-unknown-linux-musl

RUN set -eu; \
    get() { curl -fsSL -o /tmp/t.tgz "$2"; echo "$1  /tmp/t.tgz" | sha256sum -c -; \
            mkdir /tmp/t; tar -xzf /tmp/t.tgz -C /tmp/t; \
            find /tmp/t -type f -name 'cargo-*' -perm -u+x -exec install -m 0755 -t /usr/local/bin {} +; \
            rm -r /tmp/t /tmp/t.tgz; }; \
    gh=https://github.com; \
    get 20e8811cceb5e48aadaec635b5f8429933d358ab701891f2eebb31a8e1c080a1 $gh/nextest-rs/nextest/releases/download/cargo-nextest-0.9.154/cargo-nextest-0.9.154-x86_64-unknown-linux-musl.tar.gz; \
    get f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c $gh/EmbarkStudios/cargo-deny/releases/download/0.22.3/cargo-deny-0.22.3-x86_64-unknown-linux-musl.tar.gz; \
    get bbb821cd0a04d712d80a667724b86139373fdf534e51cdbf158ece6d90613267 $gh/taiki-e/cargo-llvm-cov/releases/download/v0.9.4/cargo-llvm-cov-x86_64-unknown-linux-musl.tar.gz; \
    get dfe6dc37d0342c891d2829b5a695aa57c2d0edecef7e7d0399a30cc6e206411e $gh/sourcefrog/cargo-mutants/releases/download/v27.1.0/cargo-mutants-x86_64-unknown-linux-gnu.tar.gz

# Named volumes inherit these permissions, so any user id can write to them.
RUN mkdir -p /cache/cargo /cache/target && chmod -R 1777 /cache
ENV CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target HOME=/tmp \
    CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only \
    CC_x86_64_unknown_linux_musl=musl-gcc
WORKDIR /src
