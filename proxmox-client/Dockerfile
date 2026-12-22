# The S3 client of Proxmox Backup Server, unmodified, from Proxmox's development packages.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

ADD --chmod=644 --checksum=sha256:136673be77aba35dcce385b28737689ad64fd785a797e57897589aed08db6e45 \
    https://enterprise.proxmox.com/debian/proxmox-archive-keyring-trixie.gpg /usr/share/keyrings/proxmox.gpg
RUN echo 'deb [signed-by=/usr/share/keyrings/proxmox.gpg] http://download.proxmox.com/debian/devel trixie main' \
        > /etc/apt/sources.list.d/proxmox.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates cargo gcc libc6-dev libssl-dev pkg-config \
        librust-proxmox-s3-client-dev=1.4.3-1 'librust-proxmox-s3-client+impl-dev=1.4.3-1' \
        librust-tokio-1+macros-dev librust-tokio-1+rt-multi-thread-dev \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml .
# Only packages, nothing from crates.io. The dependencies first, because they take minutes.
RUN mkdir .cargo src && echo 'fn main() {}' > src/main.rs \
 && printf '[source.crates-io]\nreplace-with = "debian"\n[source.debian]\ndirectory = "/usr/share/cargo/registry"\n' \
        > .cargo/config.toml \
 && cargo build --offline
COPY . .
RUN touch src/main.rs && cargo build --offline
CMD ["./run.sh"]
