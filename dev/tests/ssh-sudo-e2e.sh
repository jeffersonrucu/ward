#!/usr/bin/env bash
# `ward ssh --sudo` end to end: a throwaway SSH server with `sudo` that asks for a
# password (dev/services/ssh-sudo/), on 127.0.0.1 only, with fake passwords generated per
# run in .dev/ssh-sudo-e2e/ (0700/0600, deleted at the end). Runs
# `e2e_sudo_against_a_real_server` (crates/wardd/tests/ssh.rs) with the real `ssh`,
# `sshpass` and `sudo`. Never touches the user's vault nor ~/.ssh. Needs Docker (the
# image build uses the network) and /usr/bin/sshpass.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
cargo="${CARGO:-$HOME/.cargo/bin/cargo}"
image=ward-teste/ssh-sudo:1
dir="$root/.dev/ssh-sudo-e2e"
name="ward-ssh-sudo-e2e-$$"

cleanup() {
    docker rm -f "$name" >/dev/null 2>&1 || true
    rm -rf "$dir"
}
trap cleanup EXIT

docker build -q -t "$image" "$root/dev/services/ssh-sudo" >/dev/null
rm -rf "$dir"
mkdir -p -m 0700 "$dir"
umask 077
for u in deploy ops nopass root; do
    # Fake, random per run; never printed.
    head -c 18 /dev/urandom | base64 | tr -d '/+=\n' >"$dir/senha-$u"
done
docker run -d --name "$name" -p 127.0.0.1::22 -v "$dir:/run/ward:ro" "$image" >/dev/null
port="$(docker port "$name" 22/tcp | sed -n 's/^127\.0\.0\.1://p' | head -n1)"
for _ in $(seq 1 50); do
    if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        break
    fi
    sleep 0.2
done
sleep 0.5
cd "$root"
WARD_E2E_SUDO_DIR="$dir" WARD_E2E_SUDO_PORT="$port" \
    "$cargo" test --all-features --locked -p wardd --test ssh e2e_sudo_against_a_real_server -- --nocapture
