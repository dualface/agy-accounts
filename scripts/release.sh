#!/usr/bin/env bash
# Cut a release of agy-accounts: bump the version, run the checks, commit, tag,
# push main and the tag, then wait for the release workflow and confirm that
# the Homebrew tap formula carries the new version.
#
#   scripts/release.sh 0.2.1
#   scripts/release.sh --dry-run 0.2.1
#   scripts/release.sh --resume 0.2.1

set -euo pipefail

REPO_SLUG=dualface/agy-accounts
TAP_SLUG=dualface/homebrew-tap
REMOTE=origin
BRANCH=main
WORKFLOW=release.yml
RUN_APPEAR_TIMEOUT=300
RUN_FINISH_TIMEOUT=1800
POLL_INTERVAL=15
BUMP_FILES=(Cargo.toml Cargo.lock README.md)

dry_run=0
resume=0
no_wait=0

usage() {
	cat >&2 <<EOF
usage: scripts/release.sh [options] <X.Y.Z>

  <X.Y.Z>          the new version, without the leading v

options:
  --dry-run        check the preconditions and print the planned changes;
                   write, commit, tag and push nothing
  --resume         skip the bump and the push; wait for the release workflow
                   of the pushed tag and confirm the Homebrew tap
  --no-wait        stop after the push; do not wait for the workflow or check
                   the tap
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
	--resume) resume=1 ;;
	--no-wait) no_wait=1 ;;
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
if ! [[ "$version" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
	die "version must look like 0.2.1 (no leading v), got: $version"
fi
[ "$resume" -eq 1 ] && [ "$dry_run" -eq 1 ] && die "--resume and --dry-run cannot be combined"
[ "$resume" -eq 1 ] && [ "$no_wait" -eq 1 ] && die "--resume and --no-wait cannot be combined"
tag="v$version"

need_tools=(git awk diff)
if [ "$resume" -eq 0 ] && [ "$dry_run" -eq 0 ]; then
	need_tools+=(cargo jq)
fi
if [ "$dry_run" -eq 0 ] && [ "$no_wait" -eq 0 ]; then
	need_tools+=(gh base64)
fi
for tool in "${need_tools[@]}"; do
	command -v "$tool" >/dev/null 2>&1 || die "missing required tool: $tool"
done
if [[ " ${need_tools[*]} " == *" gh "* ]]; then
	gh auth status >/dev/null 2>&1 || die "gh is not authenticated; run: gh auth login"
fi

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

workdir="$(mktemp -d)"
restore_bump=0
cleanup() {
	# Undo a bump that was written but never committed, so a failed check
	# leaves the working tree as it was.
	if [ "$restore_bump" -eq 1 ]; then
		git checkout --quiet -- "${BUMP_FILES[@]}" || true
	fi
	rm -rf "$workdir"
}
trap cleanup EXIT

# semver_gt A B: true when A is strictly greater than B (both X.Y.Z).
semver_gt() {
	awk -v a="$1" -v b="$2" 'BEGIN {
		split(a, av, "."); split(b, bv, ".");
		for (i = 1; i <= 3; i++) {
			if ((av[i] + 0) > (bv[i] + 0)) exit 0;
			if ((av[i] + 0) < (bv[i] + 0)) exit 1;
		}
		exit 1;
	}'
}

# package_version FILE: the [package] version of a Cargo.toml.
package_version() {
	awk '
		/^\[/ { in_pkg = ($0 == "[package]") }
		in_pkg && /^version[[:space:]]*=[[:space:]]*"/ {
			split($0, parts, "\""); print parts[2]; exit
		}' "$1"
}

# Each bump_* SRC DST writes SRC with the version replaced to DST and fails
# unless it replaced exactly the expected number of occurrences.
bump_cargo_toml() {
	awk -v cur="$current" -v new="$version" '
		/^\[/ { in_pkg = ($0 == "[package]") }
		in_pkg && $0 == "version = \"" cur "\"" { $0 = "version = \"" new "\""; n++ }
		{ print }
		END { if (n != 1) exit 3 }' "$1" >"$2" ||
		die "expected exactly one 'version = \"$current\"' in the [package] section of Cargo.toml"
}

bump_cargo_lock() {
	awk -v cur="$current" -v new="$version" '
		prev == "name = \"agy-accounts\"" && $0 == "version = \"" cur "\"" {
			$0 = "version = \"" new "\""; n++
		}
		{ print; prev = $0 }
		END { if (n != 1) exit 3 }' "$1" >"$2" ||
		die "expected exactly one agy-accounts $current entry in Cargo.lock; run cargo build first"
}

bump_readme() {
	# Literal replacement of the two sample version strings in README's
	# update-check section; other mentions of the old version stay.
	awk -v cur="$current" -v new="$version" '
		function swap(line, from, to,    i, out) {
			out = ""
			while ((i = index(line, from)) > 0) {
				out = out substr(line, 1, i - 1) to
				line = substr(line, i + length(from))
				n++
			}
			return out line
		}
		{
			$0 = swap($0, "agy-accounts " cur " (", "agy-accounts " new " (")
			$0 = swap($0, "version " cur " (", "version " new " (")
			print
		}
		END { if (n != 2) exit 3 }' "$1" >"$2" ||
		die "expected exactly two sample version strings for $current in README.md (agy-accounts $current ( and version $current ()"
}

check_preconditions() {
	step "checking preconditions for $tag"
	local branch
	branch="$(git symbolic-ref --quiet --short HEAD)" || die "HEAD is detached; check out $BRANCH"
	[ "$branch" = "$BRANCH" ] || die "releases are cut from $BRANCH, current branch is $branch"
	[ -z "$(git status --porcelain)" ] || die "the working tree has uncommitted or untracked changes"
	# --no-tags: a remote tag must not turn into a local one here, so the two
	# tag checks below report where the tag really is.
	git fetch --quiet --no-tags "$REMOTE" "refs/heads/$BRANCH:refs/remotes/$REMOTE/$BRANCH" ||
		die "cannot fetch $REMOTE/$BRANCH"
	[ "$(git rev-parse HEAD)" = "$(git rev-parse "refs/remotes/$REMOTE/$BRANCH")" ] ||
		die "HEAD is not the same commit as $REMOTE/$BRANCH; pull or push first"
	current="$(package_version Cargo.toml)"
	[[ "$current" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "cannot read the package version from Cargo.toml"
	semver_gt "$version" "$current" || die "new version $version must be greater than the current $current"
	if git rev-parse --quiet --verify "refs/tags/$tag" >/dev/null; then
		die "tag $tag already exists locally"
	fi
	local remote_tag
	remote_tag="$(git ls-remote --tags "$REMOTE" "refs/tags/$tag")" || die "cannot list tags on $REMOTE"
	[ -z "$remote_tag" ] ||
		die "tag $tag already exists on $REMOTE; to finish that release run: scripts/release.sh --resume $version"
	base="$(git rev-parse HEAD)"
	printf 'current version %s, new version %s\n' "$current" "$version" >&2
}

write_bump() {
	local dir="$1"
	bump_cargo_toml Cargo.toml "$dir/Cargo.toml"
	bump_cargo_lock Cargo.lock "$dir/Cargo.lock"
	bump_readme README.md "$dir/README.md"
}

wait_for_workflow() {
	local commit run_id deadline
	commit="$(git rev-parse "refs/tags/$tag^{commit}")"
	step "waiting for the $WORKFLOW run of $tag"
	deadline=$(($(date +%s) + RUN_APPEAR_TIMEOUT))
	while :; do
		run_id="$(gh run list --repo "$REPO_SLUG" --workflow "$WORKFLOW" --branch "$tag" \
			--event push --limit 20 --json databaseId,headSha \
			--jq "map(select(.headSha == \"$commit\")) | .[0].databaseId // empty")" ||
			die "cannot list workflow runs of $REPO_SLUG"
		[ -n "$run_id" ] && break
		[ "$(date +%s)" -lt "$deadline" ] ||
			die "no $WORKFLOW run for $tag after ${RUN_APPEAR_TIMEOUT}s; check: gh run list --repo $REPO_SLUG --workflow $WORKFLOW
when it finishes, run: scripts/release.sh --resume $version"
		sleep "$POLL_INTERVAL"
	done
	printf 'run: https://github.com/%s/actions/runs/%s\n' "$REPO_SLUG" "$run_id" >&2
	local state status conclusion
	deadline=$(($(date +%s) + RUN_FINISH_TIMEOUT))
	while :; do
		state="$(gh run view "$run_id" --repo "$REPO_SLUG" --json status,conclusion \
			--jq '.status + " " + .conclusion')" || die "cannot read workflow run $run_id"
		status="${state%% *}"
		conclusion="${state#* }"
		[ "$status" = completed ] && break
		[ "$(date +%s)" -lt "$deadline" ] ||
			die "workflow run $run_id did not finish within ${RUN_FINISH_TIMEOUT}s (status: $status)
when it finishes, run: scripts/release.sh --resume $version"
		printf '  %s, checking again in %ss...\n' "$status" "$POLL_INTERVAL" >&2
		sleep "$POLL_INTERVAL"
	done
	[ "$conclusion" = success ] ||
		die "the release workflow ended with '$conclusion'; inspect: gh run view $run_id --repo $REPO_SLUG --log-failed
then fix the cause, rerun the workflow, and run: scripts/release.sh --resume $version"
	printf 'workflow run %s succeeded\n' "$run_id" >&2
}

tap_version() {
	gh api "repos/$TAP_SLUG/contents/Formula/agy-accounts.rb" --jq .content | base64 -d |
		awk -F'"' '/^[[:space:]]*version[[:space:]]+"/ { print $2; exit }'
}

confirm_tap() {
	step "confirming the $TAP_SLUG formula"
	local found
	found="$(tap_version)" || die "cannot read Formula/agy-accounts.rb from $TAP_SLUG"
	if [ "$found" != "$version" ]; then
		printf 'tap formula is at %s; syncing it to %s\n' "${found:-unknown}" "$version" >&2
		"$root/scripts/sync-homebrew-tap.sh" --skip-wait "$tag"
		found="$(tap_version)" || die "cannot read Formula/agy-accounts.rb from $TAP_SLUG"
		[ "$found" = "$version" ] ||
			die "tap formula is at ${found:-unknown} after the sync, expected $version"
	fi
	printf 'tap formula is at %s\n' "$version" >&2
}

print_done() {
	step "released $tag"
	cat >&2 <<EOF
release:  https://github.com/${REPO_SLUG}/releases/tag/${tag}
formula:  https://github.com/${TAP_SLUG}/blob/main/Formula/agy-accounts.rb
upgrade:  brew update && brew upgrade agy-accounts
EOF
}

if [ "$resume" -eq 1 ]; then
	step "resuming $tag"
	git fetch --quiet "$REMOTE" "refs/tags/$tag:refs/tags/$tag" 2>/dev/null ||
		die "tag $tag is not on $REMOTE; run scripts/release.sh $version first"
	tagged="$(git show "refs/tags/$tag:Cargo.toml" | package_version /dev/stdin)"
	[ "$tagged" = "$version" ] || die "Cargo.toml at $tag has version ${tagged:-unknown}, expected $version"
	wait_for_workflow
	confirm_tap
	print_done
	exit 0
fi

current=
base=
check_preconditions

if [ "$dry_run" -eq 1 ]; then
	write_bump "$workdir"
	step "changes that would be committed as 'Bump agy-accounts to $version'"
	for f in "${BUMP_FILES[@]}"; do
		diff -u --label "a/$f" --label "b/$f" "$f" "$workdir/$f" || true
	done
	step "steps that would follow"
	cat >&2 <<EOF
  cargo test --locked
  cargo clippy --all-targets --locked -- -D warnings
  git commit -m "Bump agy-accounts to $version"
  git tag -a $tag -m "agy-accounts $version"
  git push --atomic $REMOTE $BRANCH $tag
EOF
	if [ "$no_wait" -eq 0 ]; then
		printf '  wait for the %s run of %s, then confirm the %s formula\n' "$WORKFLOW" "$tag" "$TAP_SLUG" >&2
	fi
	printf '\ndry run: nothing was written, committed, tagged or pushed\n' >&2
	exit 0
fi

step "bumping $current -> $version"
write_bump "$workdir"
restore_bump=1
for f in "${BUMP_FILES[@]}"; do
	cat "$workdir/$f" >"$f"
done

step "running checks"
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings

meta_version="$(cargo metadata --locked --format-version 1 |
	jq -r '.packages[] | select(.name == "agy-accounts") | .version')"
[ "$meta_version" = "$version" ] || die "cargo metadata reports version ${meta_version:-unknown}, expected $version"
changed="$(git status --porcelain | awk '{ print $2 }' | sort | tr '\n' ' ')"
[ "$changed" = "Cargo.lock Cargo.toml README.md " ] ||
	die "expected changes only in Cargo.lock Cargo.toml README.md, got: $changed"

step "committing and tagging $tag"
git commit --quiet -m "Bump agy-accounts to $version" -- "${BUMP_FILES[@]}"
restore_bump=0
git tag -a "$tag" -m "agy-accounts $version"

step "pushing $BRANCH and $tag to $REMOTE"
if ! git push --atomic "$REMOTE" "refs/heads/$BRANCH:refs/heads/$BRANCH" "refs/tags/$tag:refs/tags/$tag"; then
	# Roll back the release commit and tag so the same command can run again.
	# The tree was clean before the bump, so the hard reset drops only them.
	git tag -d "$tag" >/dev/null
	git reset --quiet --hard "$base"
	die "push failed; removed the local tag $tag and reset $BRANCH to ${base:0:12}.
Fix the cause and run the same command again. If $REMOTE did get $tag, run:
  scripts/release.sh --resume $version"
fi

if [ "$no_wait" -eq 1 ]; then
	step "pushed $tag"
	cat >&2 <<EOF
The release workflow builds the archives and syncs the tap. To wait for it
and confirm the tap later, run:
  scripts/release.sh --resume $version
EOF
	exit 0
fi

wait_for_workflow
confirm_tap
print_done
