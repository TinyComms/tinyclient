#!/usr/bin/env bash
# Build and launch this checkout of tinyclient in an isolated named profile (default: dev)
# side-by-side with your installed tinyclient, or pack a portable archive for friends to test.
#
#   ./scripts/dev-run.sh [--profile dev] [--release] [--no-build] [--pack] [--stop]
set -euo pipefail

profile="dev"
release=0
no_build=0
pack=0
stop_only=0
out_dir=""

while [ $# -gt 0 ]; do
    case "$1" in
        --profile) profile="${2:?--profile needs a value}"; shift 2 ;;
        --release) release=1; shift ;;
        --no-build) no_build=1; shift ;;
        --pack) pack=1; shift ;;
        --out-dir) out_dir="${2:?--out-dir needs a value}"; shift 2 ;;
        --stop) stop_only=1; shift ;;
        -h|--help) sed -n '2,6p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "dev-run.sh: unknown option: $1" >&2; exit 2 ;;
    esac
done

profile=$(printf '%s' "$profile" | tr '[:upper:]' '[:lower:]')
if [ -z "$profile" ] || [ "$profile" = "default" ] || ! printf '%s\n' "$profile" | grep -Eq '^[a-z0-9][a-z0-9_-]{0,31}$'; then
    echo "dev-run.sh: invalid --profile '$profile' (use 1..32 lowercase letters, digits, '-' or '_', not 'default')" >&2
    exit 2
fi

repo_root=$(cd "$(dirname "$0")/.." && pwd)
target_root="${CARGO_TARGET_DIR:-$repo_root/target}"
flavor=$([ "$release" -eq 1 ] && echo release || echo debug)
target_dir="$target_root/$flavor"
stage_root="${XDG_CACHE_HOME:-$HOME/.cache}/tinyclient-dev-bin/$profile"
pid_file="$stage_root/client.pid"
bins=(chatd mediad tinyclient-login tinyclient)

stop_profile() {
    if [ -f "$pid_file" ]; then
        pid=$(cat "$pid_file" 2>/dev/null || true)
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            kill "$pid" 2>/dev/null || true
        fi
        rm -f "$pid_file"
    fi
    pkill -f "$stage_root/chatd" 2>/dev/null || true
    pkill -f "$stage_root/tinyclient" 2>/dev/null || true
}

if [ "$stop_only" -eq 1 ]; then
    stop_profile
    echo "Stopped profile '$profile' processes."
    exit 0
fi

if [ "$no_build" -eq 0 ]; then
    args=(build -p chatd -p mediad -p login -p tinyclient --features tinyclient/gui)
    [ "$release" -eq 1 ] && args=(build --release -p chatd -p mediad -p login -p tinyclient --features tinyclient/gui)
    echo "Building $flavor binaries for profile '$profile'..."
    (cd "$repo_root" && cargo "${args[@]}")
fi

for b in "${bins[@]}"; do
    [ -x "$target_dir/$b" ] || { echo "dev-run.sh: missing $target_dir/$b (re-run without --no-build)" >&2; exit 1; }
done

if [ "$pack" -eq 1 ]; then
    dest_root="${out_dir:-$repo_root/dist}"
    mkdir -p "$dest_root"
    sha=$(git -C "$repo_root" rev-parse --short=7 HEAD 2>/dev/null || echo local)
    os=$(uname -s | tr '[:upper:]' '[:lower:]')
    arch=$(uname -m)
    pack_dir=$(mktemp -d)
    trap 'rm -rf "$pack_dir"' EXIT
    for b in "${bins[@]}"; do
        cp "$target_dir/$b" "$pack_dir/$b"
    done
    cat >"$pack_dir/launch-$profile.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
here=\$(cd "\$(dirname "\$0")" && pwd)
unset TINYCLIENT_DIR
export TINYCLIENT_PROFILE=$profile
exec "\$here/tinyclient" --profile $profile "\$@"
EOF
    chmod +x "$pack_dir/launch-$profile.sh"
    out_tar="$dest_root/tinyclient-$profile-$sha-$os-$arch.tar.gz"
    tar -czf "$out_tar" -C "$pack_dir" .
    echo "Packed side-by-side preview archive: $out_tar"
    echo "Unpack and run ./launch-$profile.sh (never touches installed tinyclient)."
    exit 0
fi

stop_profile
mkdir -p "$stage_root"
for b in "${bins[@]}"; do
    cp -f "$target_dir/$b" "$stage_root/$b"
    chmod +x "$stage_root/$b"
done

unset TINYCLIENT_DIR || true
export TINYCLIENT_PROFILE="$profile"
export TINYCLIENT_CHATD="$stage_root/chatd"
export TINYCLIENT_MEDIAD="$stage_root/mediad"
export TINYCLIENT_LOGIN="$stage_root/tinyclient-login"

echo "Launching tinyclient [$profile] from $stage_root..."
"$stage_root/tinyclient" --profile "$profile" >/dev/null 2>&1 &
echo $! >"$pid_file"
echo "Running tinyclient [$profile] (PID $(cat "$pid_file")). Stop with: ./scripts/dev-run.sh --profile $profile --stop"
