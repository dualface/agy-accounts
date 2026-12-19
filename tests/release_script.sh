#!/usr/bin/env bash
# ok and ko always succeed, so "check && ok || ko" never runs both.
# shellcheck disable=SC2015
# Exercise scripts/release.sh against the committed HEAD in a throwaway clone
# whose origin is a local bare repository. Nothing leaves this machine: gh is
# replaced by a fake, and the tap sync script by stubs, for the post-push steps.
#
#   tests/release_script.sh
#
# Commit the changes under test first; uncommitted edits are not in the clone.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/release-script-test}"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid

pass=0 fail=0
ok() { printf 'PASS %s\n' "$1"; pass=$((pass + 1)); }
ko() { printf 'FAIL %s\n' "$1"; fail=$((fail + 1)); }

git init -q --bare "$T/origin.git"
git -C "$ROOT" push -q "$T/origin.git" HEAD:refs/heads/main
git -C "$T/origin.git" symbolic-ref HEAD refs/heads/main
git clone -q "$T/origin.git" "$T/work"
W="$T/work"

# Versions relative to the current one, so the test keeps working after
# each release.
CUR="$(awk -F'"' '/^\[/ { p = ($0 == "[package]") } p && /^version/ { print $2; exit }' "$W/Cargo.toml")"
IFS=. read -r MA MI PA <<<"$CUR"
NEXT="$MA.$MI.$((PA + 1))"
TAG="v$NEXT"
[ "$CUR" != 0.0.0 ] || { echo "current version 0.0.0 leaves no lower version to test" >&2; exit 1; }
LOWER=0.0.0
REAL_PATH="$PATH"

# Fake tools.
mkdir -p "$T/bin" "$T/nogh"
cat >"$T/bin/gh" <<'EOF'
#!/usr/bin/env bash
state=${FAKE_STATE:?}
echo "gh $*" >>"$state/gh.log"
case "$1 $2" in
"auth status") exit 0 ;;
"run list")
	[ "${FAKE_HANG:-}" = list ] && exec sleep 30.123
	echo 4242
	;;
"run view")
	[ "${FAKE_HANG:-}" = view ] && exec sleep 30.123
	if [ "$(cat "$state/conclusion")" = pending ]; then echo "in_progress "; else echo "completed $(cat "$state/conclusion")"; fi
	;;
api*) printf '  version "%s"\n' "$(cat "$state/tap")" | base64 ;;
*) echo "fake gh: unexpected $*" >&2; exit 9 ;;
esac
EOF
chmod +x "$T/bin/gh"
# A PATH with every real tool but gh.
for t in git awk diff cargo jq base64 sort tr cat mktemp rm dirname date sleep make bash env sed grep head; do
	p="$(command -v "$t")" && ln -sf "$p" "$T/nogh/$t"
done
cat >"$T/failcargo" <<'EOF'
#!/usr/bin/env bash
[ "$1" = test ] && { echo "fake cargo: test failed" >&2; exit 101; }
exec REALCARGO "$@"
EOF
sed -i "s|REALCARGO|$(command -v cargo)|" "$T/failcargo"
mkdir -p "$T/failbin" && cp "$T/failcargo" "$T/failbin/cargo" && chmod +x "$T/failbin/cargo"
# Skips test and clippy, for the cases that fail after them; metadata stays real.
mkdir -p "$T/passbin"
# shellcheck disable=SC2016 # expands when the fake runs
printf '#!/usr/bin/env bash
case "$1" in test | clippy) exit 0 ;; esac
exec %s "$@"
' "$(command -v cargo)" >"$T/passbin/cargo"
chmod +x "$T/passbin/cargo"

export FAKE_STATE="$T/state"
mkdir -p "$FAKE_STATE"

run() { (cd "$W" && "$@") >"$T/out" 2>&1; }
same_state() {
	[ -z "$(git -C "$W" status --porcelain)" ] && [ "$(git -C "$W" rev-parse HEAD)" = "$base" ] &&
		! git -C "$W" rev-parse -q --verify "refs/tags/$TAG" >/dev/null
}
expect_fail() {
	local name="$1" msg="$2"
	shift 2
	if run "$@"; then
		ko "$name (exit 0)"
	elif ! grep -q -- "$msg" "$T/out"; then
		ko "$name (missing '$msg')"; sed 's/^/    /' "$T/out"
	elif ! same_state; then
		ko "$name (state changed)"
	else ok "$name"; fi
}

base="$(git -C "$W" rev-parse HEAD)"
export PATH="$T/bin:$REAL_PATH"

# --- dry run
if run scripts/release.sh --dry-run "$NEXT" && grep -qx "+version = \"$NEXT\"" "$T/out" &&
	grep -q "^+agy-accounts $NEXT (" "$T/out" && grep -q 'nothing was written' "$T/out" && same_state; then
	ok "dry-run prints the diff and changes nothing"
else ko "dry-run"; sed 's/^/    /' "$T/out"; fi
[ "$(grep -c "^[-+][^-+]" "$T/out")" = 8 ] && ok "dry-run diff has 4 removed + 4 added lines" ||
	{ ko "dry-run diff line count"; grep '^[-+][^-+]' "$T/out"; }

# --- preconditions
expect_fail "format trailing dot" "version must look like" scripts/release.sh "$NEXT."
expect_fail "format leading v" "version must look like" scripts/release.sh "$TAG"
expect_fail "format leading zero" "version must look like" scripts/release.sh 0.02.1
expect_fail "not greater (equal)" "must be greater" scripts/release.sh --no-wait "$CUR"
expect_fail "not greater (lower)" "must be greater" scripts/release.sh --no-wait "$LOWER"
PATH="$T/nogh" expect_fail "gh missing" "missing required tool: gh" scripts/release.sh "$NEXT"
PATH="$T/nogh" expect_fail "dry-run checks gh too" "missing required tool: gh" scripts/release.sh --dry-run "$NEXT"
PATH="$T/nogh" run scripts/release.sh --dry-run --no-wait "$NEXT" && same_state && ok "dry-run --no-wait works without gh" ||
	{ ko "dry-run --no-wait without gh"; sed 's/^/    /' "$T/out"; }
git -C "$W" checkout -q -b other
expect_fail "not on main" "releases are cut from main" scripts/release.sh --no-wait "$NEXT"
git -C "$W" checkout -q main
touch "$W/stray"
if run scripts/release.sh --no-wait "$NEXT"; then ko "dirty tree (exit 0)"; else grep -q "uncommitted" "$T/out" && ok "dirty tree" || ko "dirty tree msg"; fi
rm "$W/stray"
git -C "$W" tag "$TAG"
if run scripts/release.sh --no-wait "$NEXT"; then ko "local tag (exit 0)"; else grep -q "already exists locally" "$T/out" && ok "local tag exists" || ko "local tag msg"; fi
git -C "$W" tag -d "$TAG" >/dev/null
git -C "$W" push -q origin "$base:refs/tags/$TAG"
expect_fail "remote tag exists" "scripts/release.sh --resume $NEXT" scripts/release.sh --no-wait "$NEXT"
# The remote tag is reported before the version and local tag checks.
git -C "$W" tag "$TAG"
if run scripts/release.sh --no-wait "$NEXT"; then ko "remote tag before local tag (exit 0)"; else
	grep -q "scripts/release.sh --resume $NEXT" "$T/out" && ok "remote tag reported before local tag" || ko "remote tag before local tag msg"
fi
git -C "$W" tag -d "$TAG" >/dev/null
git -C "$W" push -q origin ":refs/tags/$TAG"
git -C "$W" tag -d "$TAG" >/dev/null 2>&1
git clone -q "$T/origin.git" "$T/other"
git -C "$T/other" commit -q --allow-empty -m ahead && git -C "$T/other" push -q origin main
expect_fail "behind origin" "not the same commit as origin/main" scripts/release.sh --no-wait "$NEXT"
git -C "$W" pull -q --ff-only
base="$(git -C "$W" rev-parse HEAD)"

# --- failed check restores the files
PATH="$T/failbin:$T/bin:$REAL_PATH" expect_fail "cargo test failure restores files" "fake cargo: test failed" scripts/release.sh --no-wait "$NEXT"

# --- a failed tag (signing with a broken gpg) rolls back the release commit
git -C "$W" config tag.gpgSign true
git -C "$W" config gpg.program false
PATH="$T/passbin:$T/bin:$REAL_PATH" expect_fail "tag failure rolls back the commit" "rolled back: no local tag $TAG" scripts/release.sh --no-wait "$NEXT"
git -C "$W" config --unset tag.gpgSign
git -C "$W" config --unset gpg.program

# Rollbacks touch only what the run created. A pre-commit hook edits an
# unrelated tracked file and refuses the commit: the edit survives, the three
# bumped files are restored.
keep_edit() {
	[ "$(git -C "$W" status --porcelain | tr '\n' ' ')" = " M LICENSE " ] &&
		[ "$(git -C "$W" rev-parse HEAD)" = "$base" ] &&
		! git -C "$W" rev-parse -q --verify "refs/tags/$TAG" >/dev/null
}
printf '#!/bin/sh\necho "hook edit" >>LICENSE\nexit 1\n' >"$W/.git/hooks/pre-commit"
chmod +x "$W/.git/hooks/pre-commit"
if PATH="$T/passbin:$T/bin:$REAL_PATH" run scripts/release.sh --no-wait "$NEXT"; then ko "refused commit (exit 0)"
elif keep_edit; then ok "refused commit keeps unrelated edits and restores the bump"
else ko "refused commit state"; git -C "$W" status --short; fi
rm "$W/.git/hooks/pre-commit"
git -C "$W" checkout -q -- LICENSE
# A post-commit hook edits LICENSE, then the tag fails: the soft rollback
# keeps the edit and drops the release commit.
printf '#!/bin/sh\necho "hook edit" >>LICENSE\n' >"$W/.git/hooks/post-commit"
chmod +x "$W/.git/hooks/post-commit"
git -C "$W" config tag.gpgSign true
git -C "$W" config gpg.program false
if PATH="$T/passbin:$T/bin:$REAL_PATH" run scripts/release.sh --no-wait "$NEXT"; then ko "tag failure with edit (exit 0)"
elif keep_edit && grep -q "rolled back: no local tag $TAG" "$T/out"; then ok "tag failure rollback keeps unrelated edits"
else ko "tag failure with edit state"; git -C "$W" status --short; sed 's/^/    /' "$T/out"; fi
rm "$W/.git/hooks/post-commit"
git -C "$W" checkout -q -- LICENSE
# A rollback step that fails is reported, not claimed as success: the broken
# gpg also takes the index lock, so restoring the bumped files fails.
printf '#!/bin/sh\ntouch "%s/.git/index.lock"\nexit 1\n' "$W" >"$T/lockgpg"
chmod +x "$T/lockgpg"
git -C "$W" config gpg.program "$T/lockgpg"
if PATH="$T/passbin:$T/bin:$REAL_PATH" run scripts/release.sh --no-wait "$NEXT"; then ko "failed rollback (exit 0)"
elif grep -q "rollback incomplete" "$T/out" && ! grep -q "rolled back: no local tag" "$T/out"; then ok "failed rollback step is reported"
else ko "failed rollback report"; sed 's/^/    /' "$T/out"; fi
rm -f "$W/.git/index.lock"
git -C "$W" config --unset tag.gpgSign
git -C "$W" config --unset gpg.program
git -C "$W" checkout -q "$base" -- Cargo.toml Cargo.lock README.md
[ -z "$(git -C "$W" status --porcelain)" ] && [ "$(git -C "$W" rev-parse HEAD)" = "$base" ] ||
	{ ko "state after failed rollback test"; git -C "$W" status --short; }

# --- a push whose tag update is refused leaves origin untouched (atomic) and
# rolls back locally; then the rerun succeeds (real cargo)
origin_main="$(git -C "$T/origin.git" rev-parse main)"
# shellcheck disable=SC2016 # expands when the hook runs
printf '#!/bin/sh\ncase "$1" in refs/tags/*) echo "tag refused by hook" >&2; exit 1 ;; esac\n' >"$T/origin.git/hooks/update"
chmod +x "$T/origin.git/hooks/update"
PATH="$T/passbin:$T/bin:$REAL_PATH" expect_fail "rejected push rolls back commit and tag" "rolled back: no local tag $TAG" scripts/release.sh --no-wait "$NEXT"
if [ "$(git -C "$T/origin.git" rev-parse main)" = "$origin_main" ] &&
	! git -C "$T/origin.git" rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
	ok "refused tag update leaves origin main and tags unchanged"
else ko "origin changed by a partly refused push"; fi
rm "$T/origin.git/hooks/update"
if run scripts/release.sh --no-wait "$NEXT"; then
	files="$(git -C "$T/origin.git" diff --name-only main~1 main | tr '\n' ' ')"
	ttype="$(git -C "$T/origin.git" cat-file -t "$TAG")"
	msg="$(git -C "$T/origin.git" log -1 --format=%s main)"
	tagc="$(git -C "$T/origin.git" rev-parse "$TAG^{commit}")"
	if [ "$files" = "Cargo.lock Cargo.toml README.md " ] && [ "$ttype" = tag ] &&
		[ "$msg" = "Bump agy-accounts to $NEXT" ] && [ "$tagc" = "$(git -C "$T/origin.git" rev-parse main)" ] &&
		grep -q "scripts/release.sh --resume $NEXT" "$T/out" && [ -z "$(git -C "$W" status --porcelain)" ]; then
		ok "full run pushes bump commit and annotated tag atomically"
	else ko "full run result: files=$files type=$ttype msg=$msg"; fi
	git -C "$T/origin.git" show main:Cargo.toml | grep -qx "version = \"$NEXT\"" && ok "Cargo.toml bumped" || ko "Cargo.toml"
	[ "$(git -C "$T/origin.git" diff --numstat main~1 main -- README.md | cut -f1,2)" = "$(printf '2\t2')" ] &&
		ok "README changes exactly the two sample lines" || ko "README line count"
	(cd "$W" && cargo metadata --locked --format-version 1 | jq -r '.packages[]|select(.name=="agy-accounts").version') | grep -qx "$NEXT" &&
		ok "cargo metadata --locked reports $NEXT" || ko "cargo metadata"
else ko "full run after hook removal"; sed 's/^/    /' "$T/out"; fi

# --- resume paths with fake gh
cp "$W/scripts/sync-homebrew-tap.sh" "$T/sync.orig"
stub_sync() {
	# shellcheck disable=SC2016 # $* and $FAKE_STATE expand when the stub runs
	printf '#!/bin/sh\necho "sync $*" >>"$FAKE_STATE/gh.log"\n%s\n' "$1" >"$W/scripts/sync-homebrew-tap.sh"
	chmod +x "$W/scripts/sync-homebrew-tap.sh"
}
expect_resume() {
	local name="$1" want="$2" msg="$3"
	: >"$FAKE_STATE/gh.log"
	if run scripts/release.sh --resume "$NEXT"; then rc=0; else rc=1; fi
	if [ "$rc" = "$want" ] && grep -q -- "$msg" "$T/out"; then ok "$name"
	else ko "$name (rc=$rc)"; sed 's/^/    /' "$T/out"; fi
}
echo success >"$FAKE_STATE/conclusion"; echo "$NEXT" >"$FAKE_STATE/tap"; stub_sync 'exit 0'
expect_resume "resume: run ok, tap current" 0 "released $TAG"
grep -q '^sync' "$FAKE_STATE/gh.log" && ko "sync must not run when tap is current" || ok "no sync when tap is current"
echo failure >"$FAKE_STATE/conclusion"
expect_resume "resume: run failed" 1 "scripts/release.sh --resume $NEXT"
echo success >"$FAKE_STATE/conclusion"; echo "$CUR" >"$FAKE_STATE/tap"
stub_sync "echo $NEXT >\"\$FAKE_STATE/tap\""
expect_resume "resume: tap stale, sync fixes it" 0 "released $TAG"
grep -qx "sync --skip-wait $TAG" "$FAKE_STATE/gh.log" && ok "sync called with --skip-wait $TAG" || { ko "sync args"; cat "$FAKE_STATE/gh.log"; }
echo "$CUR" >"$FAKE_STATE/tap"; stub_sync 'exit 0'
expect_resume "resume: tap still stale after sync" 1 "after the sync, expected $NEXT"
# Bounded waits: a hung query stops at the deadline with the --resume hint.
echo success >"$FAKE_STATE/conclusion"; echo "$NEXT" >"$FAKE_STATE/tap"
start=$(date +%s)
FAKE_HANG=list AGY_RELEASE_RUN_APPEAR_TIMEOUT=2 expect_resume "resume: hung run list hits the deadline" 1 "no release.yml run for $TAG after 2s"
grep -q "scripts/release.sh --resume $NEXT" "$T/out" && [ $(($(date +%s) - start)) -lt 15 ] &&
	ok "hung run list stops in time with the --resume hint" || ko "hung run list timing or hint"
start=$(date +%s)
FAKE_HANG=view AGY_RELEASE_RUN_FINISH_TIMEOUT=2 expect_resume "resume: hung run view hits the deadline" 1 "did not finish within 2s"
[ $(($(date +%s) - start)) -lt 15 ] && ok "hung run view stops in time" || ko "hung run view timing"
echo pending >"$FAKE_STATE/conclusion"
AGY_RELEASE_RUN_FINISH_TIMEOUT=3 AGY_RELEASE_POLL_INTERVAL=1 expect_resume "resume: run still pending hits the deadline" 1 "status: in_progress"
sleep 1
pgrep -f '^sleep 30\.123$' >/dev/null && ko "with_timeout left the hung query running" || ok "no hung query left running"
cp "$T/sync.orig" "$W/scripts/sync-homebrew-tap.sh"
if run scripts/release.sh --resume "$MA.$MI.$((PA + 9))"; then ko "resume missing tag (exit 0)"; else grep -q "is not on origin" "$T/out" && ok "resume: missing tag" || { ko "resume missing tag msg"; cat "$T/out"; }; fi

# --- make target
if (cd "$W" && make release) >"$T/out" 2>&1; then ko "make without VERSION"; else grep -q "usage: make release VERSION" "$T/out" && ok "make release without VERSION" || ko "make msg"; fi
if (cd "$W" && make release VERSION=v1) >"$T/out" 2>&1; then ko "make passes VERSION"; else grep -q "version must look like" "$T/out" && ok "make release passes VERSION to the script" || ko "make VERSION msg"; fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
