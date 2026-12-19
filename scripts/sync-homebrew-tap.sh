#!/usr/bin/env bash
# Regenerate Formula/agy-accounts.rb in dualface/homebrew-tap from a published
# GitHub Release's checksums.txt.
#
#   scripts/sync-homebrew-tap.sh v0.2.0
#   scripts/sync-homebrew-tap.sh --dry-run --checksums dist/checksums.txt v0.2.0

set -euo pipefail

REPO_SLUG=dualface/agy-accounts
TAP_SLUG=dualface/homebrew-tap
TAP_TARGETS=(aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu aarch64-apple-darwin x86_64-apple-darwin)
WAIT_TIMEOUT=1200
WAIT_INTERVAL=15

dry_run=0
skip_wait=0
checksums_file=

usage() {
	cat >&2 <<EOF
usage: scripts/sync-homebrew-tap.sh [options] <version>

  <version>        release tag vX.Y.Z

options:
  --dry-run        print the generated formula to stdout; do not clone or push
  --checksums F    read checksums from local file F instead of downloading them
  --skip-wait      do not poll for the release; download checksums.txt at once
  -h, --help       show this message
EOF
	exit 2
}

die() {
	printf 'error: %s\n' "$*" >&2
	exit 1
}

step() {
	printf '\n==> %s\n' "$*" >&2
}

version=
while [ $# -gt 0 ]; do
	case "$1" in
	--dry-run) dry_run=1 ;;
	--skip-wait) skip_wait=1 ;;
	--checksums)
		shift
		[ $# -gt 0 ] || die "--checksums needs a file path"
		checksums_file="$1"
		;;
	-h | --help) usage ;;
	-*) die "unknown option: $1" ;;
	*)
		[ -n "$version" ] && die "unexpected extra argument: $1"
		version="$1"
		;;
	esac
	shift
done

[ -n "$version" ] || usage

if ! [[ "$version" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
	die "version must look like v0.2.0, got: $version"
fi
bare_version="${version#v}"

command -v awk >/dev/null 2>&1 || die "missing required tool: awk"

need_gh=0
if [ -z "$checksums_file" ] || [ "$dry_run" -eq 0 ]; then
	need_gh=1
fi
if [ "$need_gh" -eq 1 ]; then
	command -v gh >/dev/null 2>&1 || die "missing required tool: gh"
	gh auth status >/dev/null 2>&1 || die "gh is not authenticated; run: gh auth login"
fi
if [ "$dry_run" -eq 0 ]; then
	command -v git >/dev/null 2>&1 || die "missing required tool: git"
fi

workdir=
cleanup() {
	if [ -n "$workdir" ] && [ -d "$workdir" ]; then
		rm -rf "$workdir"
	fi
}
trap cleanup EXIT

workdir="$(mktemp -d)"

if [ -n "$checksums_file" ]; then
	[ -f "$checksums_file" ] || die "no such checksums file: $checksums_file"
	cp "$checksums_file" "$workdir/checksums.txt"
elif [ "$skip_wait" -eq 1 ]; then
	step "reading checksums.txt from $version"
	gh release download "$version" --repo "$REPO_SLUG" --pattern checksums.txt --dir "$workdir"
else
	step "waiting for release assets (timeout ${WAIT_TIMEOUT}s)"
	deadline=$(($(date +%s) + WAIT_TIMEOUT))
	while :; do
		if gh release view "$version" --repo "$REPO_SLUG" --json assets \
			--jq '[.assets[].name] | index("checksums.txt")' 2>/dev/null | grep -q '^[0-9]'; then
			printf 'release %s is published with checksums.txt\n' "$version" >&2
			break
		fi
		if [ "$(date +%s)" -ge "$deadline" ]; then
			die "timed out waiting for $version; check: gh run list --repo $REPO_SLUG"
		fi
		printf '  still building, retrying in %ss...\n' "$WAIT_INTERVAL" >&2
		sleep "$WAIT_INTERVAL"
	done
	gh release download "$version" --repo "$REPO_SLUG" --pattern checksums.txt --dir "$workdir"
fi

# checksums.txt is `sha256sum -- *` output: "<hash>  <filename>".
sha_for() {
	local name="$1" sha
	sha="$(awk -v want="$name" '
		$2 == want || $2 == "*" want {
			if (found++) exit 2
			value = $1
		}
		END {
			if (found == 1) print value
			else exit 1
		}' "$workdir/checksums.txt")" || die "expected exactly one checksum for $name in checksums.txt"
	[[ "$sha" =~ ^[0-9a-f]{64}$ ]] || die "invalid checksum for $name in checksums.txt"
	printf '%s' "$sha"
}

sha_aarch64_apple_darwin=
sha_x86_64_apple_darwin=
sha_aarch64_unknown_linux_gnu=
sha_x86_64_unknown_linux_gnu=
for target in "${TAP_TARGETS[@]}"; do
	name="agy-accounts-${target}.tar.gz"
	sha="$(sha_for "$name")"
	case "$target" in
	aarch64-apple-darwin) sha_aarch64_apple_darwin="$sha" ;;
	x86_64-apple-darwin) sha_x86_64_apple_darwin="$sha" ;;
	aarch64-unknown-linux-gnu) sha_aarch64_unknown_linux_gnu="$sha" ;;
	x86_64-unknown-linux-gnu) sha_x86_64_unknown_linux_gnu="$sha" ;;
	esac
	printf '  %s  %s\n' "$name" "$sha" >&2
done

asset_url() {
	printf 'https://github.com/%s/releases/download/%s/agy-accounts-%s.tar.gz' "$REPO_SLUG" "$version" "$1"
}

formula="$(
	cat <<EOF
class AgyAccounts < Formula
  desc "Run Antigravity CLI (agy) under several accounts at once"
  homepage "https://github.com/${REPO_SLUG}"
  version "${bare_version}"
  license "MIT"

  on_macos do
    on_arm do
      url "$(asset_url aarch64-apple-darwin)"
      sha256 "${sha_aarch64_apple_darwin}"
    end
    on_intel do
      url "$(asset_url x86_64-apple-darwin)"
      sha256 "${sha_x86_64_apple_darwin}"
    end
  end

  on_linux do
    on_arm do
      url "$(asset_url aarch64-unknown-linux-gnu)"
      sha256 "${sha_aarch64_unknown_linux_gnu}"
    end
    on_intel do
      url "$(asset_url x86_64-unknown-linux-gnu)"
      sha256 "${sha_x86_64_unknown_linux_gnu}"
    end
  end

  def install
    bin.install "agy-accounts"
    libexec.install "agy-mount" if OS.linux?
    bin.install_symlink "agy-accounts" => "agy-1"
    bin.install_symlink "agy-accounts" => "agy-2"
    bin.install_symlink "agy-accounts" => "agy-3"
    bin.install_symlink "agy-accounts" => "agyc"
  end

  def caveats
    if OS.mac?
      return <<~EOS
        Install Antigravity CLI (agy) separately. Sign in once per account with
        agy-1 login and agy-2 login. macOS profile support is experimental.
        Compatible upgrades keep sessions running. Check agy-accounts status.
        For older or incompatible daemons, wait for sessions to finish and run
        agy-accounts stop once. The next launch starts the new daemon.
      EOS
    end

    <<~EOS
      agy-accounts requires Linux 5.6+, fusermount3 (fuse3), acl (setfacl),
      libcap2-bin (setcap), and a local agy installation.

      Install (or refresh after \`brew upgrade\`) the privileged mount helper
      as your normal user:
        agy-accounts install-helper

      Before uninstalling, remove the mount helper with:
        agy-accounts uninstall-helper

      Default links agy-1..agy-3 and agyc are installed in #{HOMEBREW_PREFIX}/bin.
      To add more account links, run:
        agy-accounts link --count 5
    EOS
  end

  test do
    assert_match "agy-accounts #{version}", shell_output("#{bin}/agy-accounts --version")
    %w[agy-1 agy-2 agy-3 agyc].each do |cmd|
      assert_predicate bin/cmd, :symlink?
    end
  end
end
EOF
)"

if [ "$dry_run" -eq 1 ]; then
	step "formula that would be written to $TAP_SLUG"
	printf '%s\n' "$formula"
	exit 0
fi

step "updating $TAP_SLUG"
gh repo clone "$TAP_SLUG" "$workdir/tap" -- --depth 1 --quiet
mkdir -p "$workdir/tap/Formula"
formula_path="$workdir/tap/Formula/agy-accounts.rb"

semver_lt() {
	awk -v a="$1" -v b="$2" 'BEGIN {
		split(a, av, "."); split(b, bv, ".");
		for (i = 1; i <= 3; i++) {
			if ((av[i] + 0) < (bv[i] + 0)) exit 0;
			if ((av[i] + 0) > (bv[i] + 0)) exit 1;
		}
		exit 1;
	}'
}

if [ -f "$formula_path" ]; then
	existing_version="$(awk -F'"' '/^[[:space:]]*version[[:space:]]+"[0-9]+\.[0-9]+\.[0-9]+"/ { print $2; exit }' "$formula_path")"
	if [[ "$existing_version" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] &&
		semver_lt "$bare_version" "$existing_version"; then
		printf 'tap already has newer version %s (requested %s); skipping downgrade\n' "$existing_version" "$bare_version" >&2
		exit 0
	fi
fi

printf '%s\n' "$formula" >"$formula_path"

if git -C "$workdir/tap" diff --quiet -- Formula/agy-accounts.rb &&
	[ -z "$(git -C "$workdir/tap" status --porcelain -- Formula/agy-accounts.rb)" ]; then
	printf 'formula already matches %s; nothing to push\n' "$version" >&2
else
	git -C "$workdir/tap" add Formula/agy-accounts.rb
	git -C "$workdir/tap" commit --quiet -m "agy-accounts ${bare_version}"
	git -C "$workdir/tap" push --quiet origin HEAD:main
	printf 'pushed formula for %s to %s\n' "$bare_version" "$TAP_SLUG" >&2
fi

step "done"
cat >&2 <<EOF
release:  https://github.com/${REPO_SLUG}/releases/tag/${version}
formula:  https://github.com/${TAP_SLUG}/blob/main/Formula/agy-accounts.rb
verify:   brew update && brew install dualface/tap/agy-accounts
EOF
