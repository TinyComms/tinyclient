#!/bin/sh
# The release captain's check for tinyclient. Read AGENTS.md ("Release captain") first.
#
# Prints the cut (every commit on origin/main since the previous vX.Y.Z tag), the next version, and
# every reason it may not ship today, then exits: 0 when it may ship, 1 when something blocks it,
# 2 when the cut cannot be worked out. It changes nothing unless --apply is passed, and an agent
# passes --apply only when Justin asked to ship, cut, or release the client.
#
#   packaging/release-cut.sh                          dry run
#   packaging/release-cut.sh --apply --summary TEXT   release commit, vX.Y.Z tag, one push
#   packaging/release-cut.sh --wait X.Y.Z             wait (up to 30m) for primary release assets
#   packaging/release-cut.sh --check-release X.Y.Z    does the GitHub release have its files?
#
# --minor or --major only when Justin named one; the default is a patch. --second-release-today
# and --through-freeze only when Justin said "second release today" or "ship through the freeze";
# the release commit's body records the phrase, and every other check still runs.
#
# "Today" is this machine's local date. The freeze file is packaging/release-freeze.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
freeze=$here/release-freeze
repo=TinyComms/tinyclient

die() { echo "release-cut: $*" >&2; exit 2; }

apply= bump=patch summary= second= through= check= wait_ver=
while [ $# -gt 0 ]; do
    case "$1" in
        --apply) apply=1 ;;
        --minor) bump=minor ;;
        --major) bump=major ;;
        --summary) [ $# -ge 2 ] || die "--summary needs a line"; summary=$2; shift ;;
        --second-release-today) second=1 ;;
        --through-freeze) through=1 ;;
        --check-release) [ $# -ge 2 ] || die "--check-release needs X.Y.Z"; check=$2; shift ;;
        --wait) [ $# -ge 2 ] || die "--wait needs X.Y.Z"; wait_ver=$2; shift ;;
        -h|--help) sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) die "unknown argument: $1" ;;
    esac
    shift
done

if [ -n "$wait_ver" ]; then
    deadline=$(($(date +%s) + 1800))
    while :; do
        if curl -fsIL --max-time 10 "https://github.com/$repo/releases/download/v$wait_ver/tinyclient-windows-x86_64-setup.exe" >/dev/null 2>&1 &&
           curl -fsIL --max-time 10 "https://github.com/$repo/releases/download/v$wait_ver/SHA256SUMS" >/dev/null 2>&1; then
            echo "ready    v$wait_ver (tinyclient-windows-x86_64-setup.exe and SHA256SUMS present)"
            exit 0
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            echo "release-cut: timed out after 30m waiting for v$wait_ver desktop assets" >&2
            exit 1
        fi
        sleep 5
    done
fi

if [ -n "$check" ]; then
    missing=0
    for name in tinyclient-windows-x86_64-setup.exe tinyclient-linux-x86_64.AppImage tinyclient-macos.zip \
        tinyclient-macos-x86_64.zip tinyclient-android-debug.apk SHA256SUMS; do
        if curl -fsIL --max-time 10 "https://github.com/$repo/releases/download/v$check/$name" >/dev/null 2>&1; then
            echo "ok       $name"
        else
            echo "MISSING  $name"
            missing=1
        fi
    done
    exit "$missing"
fi

git() { command git -C "$root" "$@"; }

today=$(date +%F)
git fetch -q --tags origin main || die "cannot fetch origin"
head=$(git rev-parse origin/main)
prev=$(git tag --merged origin/main --list 'v*' --sort=-v:refname | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | head -1 || true)
[ -n "$prev" ] || die "no vX.Y.Z tag on origin/main"
prev_sha=$(git rev-parse "$prev^{commit}")
# The same line packaging/ci-label.sh reads.
version=$(git show origin/main:Cargo.toml | sed -n 's/^version = "\(.*\)"/\1/p' | head -1)
echo "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || die "cannot read the version in origin/main's Cargo.toml"
next=$(echo "$version" | awk -F. -v b="$bump" '{
    if (b == "major") print $1 + 1 ".0.0"; else if (b == "minor") print $1 "." $2 + 1 ".0"; else print $1 "." $2 "." $3 + 1 }')

if released=$(gh release view "$prev" -R "$repo" --json assets --jq '.assets | length' 2>/dev/null); then
    released="published, $released files"
else
    released="not published"
fi
echo "tinyclient release cut ($( [ -n "$apply" ] && echo apply || echo dry run ))"
echo "today (local)  $today"
echo "origin/main    $(git log -1 --format='%h %s' "$head")"
echo "last tag       $prev at $(git log -1 --format=%h "$prev_sha"), $(git log -1 --date=format-local:%F --format=%cd "$prev_sha"), GitHub release $released"
echo "next           v$next ($bump; Cargo.toml on main is $version)"
echo
count=$(git rev-list --count "$prev_sha..$head")
echo "commits since $prev ($count):"
if [ "$count" -eq 0 ]; then
    echo "  (none)"
else
    git log --format='  %h %ad %s' --date=format-local:%F "$prev_sha..$head"
fi
echo

blocked=0
ok() { echo "  ok     $*"; }
block() { echo "  BLOCK  $*"; blocked=$((blocked + 1)); }
over() { echo "  over   $*"; }

echo "checks:"

# Freeze: one inclusive range per line, YYYY-MM-DD YYYY-MM-DD. A line that does not parse blocks.
if [ ! -f "$freeze" ]; then
    block "freeze: $freeze is missing"
else
    hit= bad= n=0
    while IFS= read -r line || [ -n "$line" ]; do
        n=$((n + 1))
        line=$(printf '%s' "$line" | sed 's/#.*//; s/^[[:space:]]*//; s/[[:space:]]*$//' | tr -d '\r')
        [ -n "$line" ] || continue
        if ! printf '%s\n' "$line" | grep -Eq '^[0-9]{4}-[0-9]{2}-[0-9]{2}[[:space:]]+[0-9]{4}-[0-9]{2}-[0-9]{2}$'; then
            bad="$bad line $n"; continue
        fi
        from=${line%%[[:space:]]*} to=${line##*[[:space:]]}
        f=$(echo "$from" | tr -d -) t=$(echo "$to" | tr -d -) d=$(echo "$today" | tr -d -)
        if [ "$f" -gt "$t" ]; then bad="$bad line $n"; continue; fi
        if [ "$d" -ge "$f" ] && [ "$d" -le "$t" ]; then hit="$from to $to (line $n)"; fi
    done < "$freeze"
    if [ -n "$bad" ]; then
        block "freeze: release-freeze does not parse at$bad"
    elif [ -z "$hit" ]; then
        ok "freeze: $today is not frozen"
    elif [ -n "$through" ]; then
        over "freeze: $today is inside $hit; Justin said \"ship through the freeze\""
    else
        block "freeze: $today is inside $hit"
    fi
fi

today_tags=$(git for-each-ref 'refs/tags/v*' \
    --format='%(refname:short) %(*committerdate:format-local:%Y-%m-%d)%(committerdate:format-local:%Y-%m-%d)' |
    awk -v d="$today" '$2 == d { printf "%s%s", sep, $1; sep = ", " }')
if [ -z "$today_tags" ]; then
    ok "today: no v* tag points at a commit made today"
else
    echo "  note   today: earlier tag(s) today: $today_tags (multiple releases per day allowed)"
fi

shippable=$(git log --format=%s "$prev_sha..$head" | grep -Evc '^Release [0-9]+\.[0-9]+\.[0-9]+: ' || true)
if [ "$shippable" -gt 0 ]; then
    ok "cut: $shippable commit(s) to ship"
else
    block "cut: nothing on origin/main since $prev but a release commit"
fi

if [ "v$version" = "$prev" ]; then
    ok "version: Cargo.toml on main matches $prev"
else
    block "version: Cargo.toml on main is $version but the last tag is $prev"
fi
if git rev-parse -q --verify "refs/tags/v$next" >/dev/null; then
    block "version: v$next already exists"
fi

# The pull request origin/main was just squash-merged from, when its head commit has the exact
# same git tree: what ran on that commit ran on this code.
same_tree_sha=
head_tree=$(git rev-parse "$head^{tree}")
pr_info=$(gh api "repos/$repo/commits/$head/pulls" \
    --jq '[.[] | select(.merged_at != null)][0] | "\(.number) \(.head.sha)"' 2>/dev/null) || pr_info=
pr_num=${pr_info%% *}
pr_sha=${pr_info#* }
if [ -n "$pr_num" ] && [ "$pr_num" != "null" ] && [ -n "$pr_sha" ] && [ "$pr_sha" != "null" ]; then
    pr_tree=$(gh api "repos/$repo/git/commits/$pr_sha" --jq '.tree.sha' 2>/dev/null) || pr_tree=
    [ "$pr_tree" != "$head_tree" ] || same_tree_sha=$pr_sha
fi

ci=$(gh run list -R "$repo" --workflow ci.yml --commit "$head" -L 1 --json status,conclusion,url \
    --jq '.[0] | "\(.status) \(.conclusion) \(.url)"' 2>/dev/null) || ci=
if [ -n "$same_tree_sha" ] && case "$ci" in "completed success "*) false ;; *) true ;; esac; then
    # Accept that pull request's green ci.yml run without waiting for a duplicate.
    pr_ci=$(gh run list -R "$repo" --workflow ci.yml --commit "$same_tree_sha" -L 1 --json status,conclusion,url \
        --jq '.[0] | "\(.status) \(.conclusion) \(.url)"' 2>/dev/null) || pr_ci=
    case "$pr_ci" in
        "completed success "*) ci="pr-green $pr_num ${pr_ci#completed success }" ;;
    esac
fi
case "$ci" in
    "completed success "*) ok "CI: green on $(git rev-parse --short "$head")" ;;
    "pr-green "*)
        pr_rest=${ci#pr-green }
        ok "CI: green on PR #${pr_rest%% *} (identical tree to $(git rev-parse --short "$head"))"
        ;;
    "") block "CI: no CI run found for $(git rev-parse --short "$head")" ;;
    *) block "CI: $(git rev-parse --short "$head") is $ci" ;;
esac

# The Windows and macOS tests (platform-matrix.yml) run on pull requests and nightly, not on every
# push to main. Only a failed Windows test job blocks: macOS runners are frequently cancelled for
# hosted capacity and perf-windows is not a test failure (docs/quality-gate.md). None yet, or one
# still running, is said and does not block: the cut does not wait for them.
pm_id=
pm_status=
pm_url=
for sha in "$head" $same_tree_sha; do
    pm=$(gh run list -R "$repo" --workflow platform-matrix.yml --commit "$sha" -L 1 --json databaseId,status,url \
        --jq '.[0] | "\(.databaseId) \(.status) \(.url)"' 2>/dev/null) || pm=
    case "$pm" in ""|"null null null") pm= ;; *)
        pm_id=${pm%% *}
        pm_rest=${pm#* }
        pm_status=${pm_rest%% *}
        pm_url=${pm_rest#* }
        break
        ;;
    esac
done
if [ -z "$pm_id" ]; then
    echo "  note   platforms: no Windows or macOS test run on this code (they run on pull requests and nightly)"
elif [ "$pm_status" != completed ]; then
    echo "  note   platforms: Windows and macOS tests are $pm_status ($pm_url); this does not block"
else
    win_bad=$(gh run view "$pm_id" -R "$repo" --json jobs \
        --jq '[.jobs[] | select(.name | startswith("test (windows-latest")) | select(.conclusion == "failure" or .conclusion == "timed_out") | .name] | join(", ")' 2>/dev/null) || win_bad=
    other_bad=$(gh run view "$pm_id" -R "$repo" --json jobs \
        --jq '[.jobs[] | select((.name | startswith("test (windows-latest")) | not) | select(.conclusion != "success" and .conclusion != "skipped" and .conclusion != null) | "\(.name)=\(.conclusion)"] | join(", ")' 2>/dev/null) || other_bad=
    if [ -n "$win_bad" ]; then
        block "platforms: Windows tests failed on this code ($win_bad): $pm_url"
    elif [ -n "$other_bad" ]; then
        ok "platforms: Windows tests green on this code"
        echo "  note   platforms: non-blocking jobs not green ($other_bad): $pm_url"
    else
        ok "platforms: Windows and macOS tests green on this code"
    fi
fi

# The lab's recorded run of the release suite on this exact SHA (e2e/README.md, docs/quality-gate.md):
# every platform driven by the real app, with a recording of each. e2e/gate.json says whether a
# missing one blocks yet: "report" until every platform's lab is in, then "enforce".
gatefile=$root/e2e/gate.json
if [ -f "$gatefile" ]; then
    e2e_context=$(sed -n 's/.*"release_context": *"\([^"]*\)".*/\1/p' "$gatefile")
    e2e_mode=$(sed -n 's/.*"release_proof": *"\([^"]*\)".*/\1/p' "$gatefile")
    # Only a status the lab's own account posted counts (`lab_actors`; an empty list trusts anyone).
    e2e_actors=$(sed -n 's/.*"lab_actors": *\(\[[^]]*\]\).*/\1/p' "$gatefile")
    e2e=$(gh api "repos/$repo/commits/$head/statuses?per_page=100" \
        --jq "[.[] | select(.context == \"$e2e_context\") | select(.creator.login as \$who | ${e2e_actors:-[]} | length == 0 or index(\$who) != null)][0] | \"\\(.state) \\(.target_url)\"" 2>/dev/null) || e2e=
    case "$e2e" in
        "success "*) ok "e2e: the lab recorded the release suite green on $(git rev-parse --short "$head"): ${e2e#success }" ;;
        ""|"null null") e2e_now="no $e2e_context status" ;;
        *) e2e_now="$e2e_context is ${e2e%% *}" ;;
    esac
    if [ -n "${e2e_now:-}" ]; then
        if [ "$e2e_mode" = enforce ]; then
            block "e2e: $e2e_now on $(git rev-parse --short "$head"); the lab has not recorded the release suite green"
        else
            echo "  note   e2e: $e2e_now on $(git rev-parse --short "$head") (release_proof is $e2e_mode, so this does not block yet)"
        fi
    fi
fi

dirty=$(git status --porcelain | wc -l | tr -d ' ')
if [ "$dirty" -eq 0 ]; then
    ok "worktree: clean"
else
    block "worktree: $dirty uncommitted or untracked path(s) in $root"
fi
branch=$(git symbolic-ref -q --short HEAD || echo detached)
if [ "$branch" = main ] && [ "$(git rev-parse HEAD)" = "$head" ]; then
    ok "branch: main at origin/main"
else
    block "branch: the release commit goes on an up-to-date main; this checkout is $branch at $(git rev-parse --short HEAD)"
fi

echo
if [ "$blocked" -gt 0 ]; then
    echo "verdict: BLOCKED ($blocked). Nothing was changed."
    exit 1
fi
if [ -z "$apply" ]; then
    echo "verdict: READY for v$next. Dry run: nothing was changed."
    exit 0
fi

# Apply: the release commit, the tag, and one push. Only after every check above passed.
[ -n "$summary" ] || die "--apply needs --summary with one line from the cut"
case "$summary" in *"
"*) die "--summary is one line" ;; esac
echo "verdict: READY. Releasing v$next."
tmp=$(mktemp)
awk -v v="$next" '!done && /^version = "/ { print "version = \"" v "\""; done = 1; next } { print }' \
    "$root/Cargo.toml" > "$tmp"
mv "$tmp" "$root/Cargo.toml"
(cd "$root" && cargo metadata --format-version=1 --offline >/dev/null 2>&1) ||
    (cd "$root" && cargo fetch -q && cargo metadata --format-version=1 --offline >/dev/null) ||
    (cd "$root" && cargo check -q) ||
    die "failed to update Cargo.lock; Cargo.toml is bumped but nothing is committed"
changed=$(git status --porcelain | awk '{ print $2 }' | sort | tr '\n' ' ')
[ "$changed" = "Cargo.lock Cargo.toml " ] || die "expected only Cargo.toml and Cargo.lock to change, got: $changed"
msg=$(mktemp)
{
    echo "Release $next: $summary"
    if [ -n "$second" ] || [ -n "$through" ]; then
        echo
        [ -z "$second" ] || echo "Justin said \"second release today\"."
        [ -z "$through" ] || echo "Justin said \"ship through the freeze\"."
    fi
} > "$msg"
git add Cargo.toml Cargo.lock
git commit -q -F "$msg"
rm -f "$msg"
git tag "v$next"
git push --atomic origin HEAD:main "v$next"
echo
echo "Pushed $(git log -1 --format='%h %s') and v$next."
echo "Next: wait for desktop assets on the GitHub release, then confirm:"
echo "  packaging/release-cut.sh --wait $next"
echo "  packaging/release-cut.sh --check-release $next"
