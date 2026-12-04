#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
#
# Installs the Bennghe agent on a server and joins it to a cluster. The control plane shows the
# exact command; it looks like this:
#
#   curl -fsSL <release>/install-agent.sh | sudo sh -s -- \
#     --cp https://bennghe.example.com --cp-key sha256:<fingerprint> --token <join token>
#
# Everything is downloaded from the release, never from the control plane, and checked against the
# release key written into this script before anything is installed.
set -eu

# Filled in when the release is published.
version="@@VERSION@@"
pubkey="@@MINISIGN_PUBKEY@@"
release_url="@@RELEASE_URL@@"

data=/var/lib/bennghe-agent
unit=/etc/systemd/system/bennghe-agent.service
cp_url="" cp_key="" token="" ca_file=""

usage() {
  cat <<USAGE
Usage: install-agent.sh --cp <url> --cp-key <fingerprint> --token <token>

  --cp           Address of the control plane.
  --cp-key       Fingerprint of its key (sha256:...). The agent trusts no other.
  --token        One-time join token. Not needed when upgrading an enrolled node.
  --ca-file      Extra CA certificates (PEM) for a control plane behind a private CA.
  --release-url  Directory holding this release, for a mirror or a development build.
  --pubkey       Release public key, for a development build.
USAGE
}

die() {
  echo "error: $*" >&2
  exit 1
}

while [ $# -gt 0 ]; do
  case "$1" in
    --cp | --cp-key | --token | --ca-file | --release-url | --pubkey)
      [ $# -ge 2 ] || die "$1 needs a value"
      case "$1" in
        --cp) cp_url=$2 ;;
        --cp-key) cp_key=$2 ;;
        --token) token=$2 ;;
        --ca-file) ca_file=$2 ;;
        --release-url) release_url=$2 ;;
        --pubkey) pubkey=$2 ;;
      esac
      shift 2
      ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; die "unknown option: $1" ;;
  esac
done

[ "$(id -u)" -eq 0 ] || die "run this as root"
[ "$(uname -s)" = Linux ] || die "the agent runs on Linux only"
[ -d /run/systemd/system ] || die "systemd is required"
arch=$(uname -m)
case "$arch" in
  x86_64 | aarch64) ;;
  arm64) arch=aarch64 ;;
  *) die "unsupported architecture: $arch" ;;
esac
case "$pubkey" in "" | "@@"*) die "this script has no release key; pass --pubkey" ;; esac
case "$release_url" in "" | "@@"*) die "this script has no release address; pass --release-url" ;; esac
if [ ! -f "$data/agent.json" ]; then
  [ -n "$cp_url" ] && [ -n "$cp_key" ] && [ -n "$token" ] || { usage >&2; die "--cp, --cp-key and --token are required"; }
fi
[ -z "$ca_file" ] || [ -r "$ca_file" ] || die "cannot read $ca_file"

install_packages() {
  if command -v apt-get >/dev/null 2>&1; then
    apt-get update -qq
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "$@" >/dev/null
  elif command -v dnf >/dev/null 2>&1; then
    dnf install -y -q "$@" || die "could not install $* (on RHEL and its rebuilds, enable EPEL first)"
  else
    die "install these packages and run again: $*"
  fi
}

missing=""
command -v curl >/dev/null 2>&1 || missing="$missing curl ca-certificates"
command -v minisign >/dev/null 2>&1 || missing="$missing minisign"
command -v wg >/dev/null 2>&1 || missing="$missing wireguard-tools"
if [ -n "$missing" ]; then
  echo "==> Installing$missing"
  # shellcheck disable=SC2086 # a list of package names
  install_packages $missing
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT INT TERM

if ! command -v docker >/dev/null 2>&1; then
  echo "==> Installing Docker"
  curl -fsSL https://get.docker.com -o "$work/get-docker.sh"
  sh "$work/get-docker.sh"
fi
systemctl enable --now docker >/dev/null 2>&1 || die "Docker could not be started"
api=$(docker version --format '{{.Server.APIVersion}}') || die "the Docker daemon does not answer"
major=${api%%.*}
minor=${api#*.}
if [ "$major" -lt 1 ] || { [ "$major" -eq 1 ] && [ "${minor%%.*}" -lt 44 ]; }; then
  die "Docker Engine API $api is too old; 1.44 or newer is required"
fi

binary="bennghe-agent-$arch-linux-musl"
echo "==> Downloading and verifying the agent"
for file in SHA256SUMS SHA256SUMS.minisig "$binary" preflight.sh bennghe-agent.service; do
  curl -fsSL "$release_url/$file" -o "$work/$file" || die "could not download $release_url/$file"
done
comment=$(minisign -VQ -m "$work/SHA256SUMS" -P "$pubkey") || die "the release signature does not verify"
case "$version" in
  "@@"*) ;;
  *)
    case " $comment " in
      *" version:$version "*) ;;
      *) die "the signed release is not version $version" ;;
    esac
    ;;
esac
(
  cd "$work"
  for file in "$binary" preflight.sh bennghe-agent.service; do
    sums=$(awk -v f="$file" '$2 == f' SHA256SUMS)
    [ -n "$sums" ] || die "$file is not listed in SHA256SUMS"
    printf '%s\n' "$sums" | sha256sum -c - >/dev/null 2>&1 || die "checksum mismatch for $file"
  done
)

echo "==> Installing"
mkdir -p "$data/bin"
chmod 700 "$data"
install -m 0755 "$work/preflight.sh" "$data/bin/preflight.sh"
# Replace by rename, so a running agent keeps its open file.
install -m 0755 "$work/$binary" "$data/bin/bennghe-agent.install"
mv -f "$data/bin/bennghe-agent.install" "$data/bin/bennghe-agent"
rm -f "$data/update.pending" "$data/update.started"
install -m 0644 "$work/bennghe-agent.service" "$unit"
ln -sf "$data/bin/bennghe-agent" /usr/local/bin/bennghe-agent

if [ -f "$data/agent.json" ]; then
  echo "==> Already enrolled; keeping the node identity"
else
  echo "==> Enrolling with $cp_url"
  set -- enroll --cp "$cp_url" --cp-key "$cp_key"
  if [ -n "$ca_file" ]; then
    install -m 0644 "$ca_file" "$data/ca.pem"
    set -- "$@" --ca-file "$data/ca.pem"
  fi
  # In the environment rather than the arguments, so it does not show in the process list.
  BN_JOIN_TOKEN="$token" "$data/bin/bennghe-agent" "$@"
fi

systemctl daemon-reload
systemctl enable bennghe-agent >/dev/null 2>&1
systemctl restart bennghe-agent || {
  journalctl -u bennghe-agent -n 30 --no-pager >&2 || true
  die "the agent did not start"
}
echo "Bennghe agent is running. Follow it with: journalctl -u bennghe-agent -f"
