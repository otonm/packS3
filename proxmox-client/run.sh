#!/bin/sh
# Starts a new server and runs the client against it. The server program is mounted at /pbs-s3d.
set -eu
dir=$(mktemp -d)
mkdir "$dir/data"
cat > "$dir/config.toml" <<EOF
data_dir = "$dir/data"
listen = "127.0.0.1:9443"
buckets = ["pbs"]
credentials_file = "$dir/credentials.toml"
tls_cert = "$dir/cert.pem"
tls_key = "$dir/key.pem"
EOF
/pbs-s3d init --config "$dir/config.toml" > "$dir/init"
value() { sed -n "s/^$1: *//p" "$dir/init"; }
/pbs-s3d serve --config "$dir/config.toml" & server=$!
until /pbs-s3d healthcheck 2>/dev/null; do kill -0 $server; sleep 0.1; done
ACCESS_KEY=$(value 'Access key') SECRET_KEY=$(value 'Secret key') FINGERPRINT=$(value Fingerprint) \
    target/debug/proxmox-client-test
kill $server
wait $server
/pbs-s3d fsck --config "$dir/config.toml"
