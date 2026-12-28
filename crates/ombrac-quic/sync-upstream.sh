#!/usr/bin/env bash
# Merges what has changed in quinn into this crate:
#
#   crates/ombrac-quic/sync-upstream.sh [BRANCH OR TAG OF QUINN]
#
# The file UPSTREAM names the commit of quinn that was merged last. The script brings that commit
# and the new one into the shape of this crate, and applies the difference between the two. As with
# `git merge`, conflicts are left in the files. Nothing is committed.
set -euo pipefail

url=https://github.com/quinn-rs/quinn
ref=${1:-0.11.x}
crate=crates/ombrac-quic

cd "$(git rev-parse --show-toplevel)"
if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
    echo "Commit or stash your changes first" >&2
    exit 1
fi

old=$(cat $crate/UPSTREAM)
git fetch --quiet --no-tags $url "$ref"
new=$(git rev-parse 'FETCH_HEAD^{commit}')
if [ "$old" = "$new" ]; then
    echo "Already up to date with $ref"
    exit
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Writes a tree that is the one of HEAD, but with the sources of quinn at commit $1
tree() {
    local src=$tmp/$1/$crate/src
    mkdir -p "$src"
    git archive "$1" quinn/src | tar -x -C "$src" --strip-components=2
    mkdir "$src/proto"
    git archive "$1" quinn-proto/src | tar -x -C "$src/proto" --strip-components=2
    mv "$src/proto/lib.rs" "$src/proto/mod.rs"

    # quinn-proto is the module `proto` here
    find "$src/proto" -name '*.rs' -exec perl -pi -e 's/(?<![\$\w])crate::/crate::proto::/g' {} +
    find "$src" -name '*.rs' -not -path "$src/proto/*" \
        -exec perl -pi -e 's/(?<![\w:])proto::/crate::proto::/g' {} +
    find "$src" -name '*.rs' -exec rustfmt --edition 2024 {} +

    echo "$1" >"$tmp/$1/$crate/UPSTREAM"
    (
        export GIT_INDEX_FILE=$tmp/index
        git read-tree HEAD
        git rm -r --quiet --cached $crate/src
        git --work-tree="$tmp/$1" add $crate/src $crate/UPSTREAM
        git write-tree
    )
}

before=$(git commit-tree -m "quinn $old" "$(tree "$old")")
after=$(git commit-tree -m "quinn $new" -p "$before" "$(tree "$new")")

echo "New in quinn:"
git --no-pager log --oneline --no-merges "$old..$new" -- quinn/src quinn-proto/src
echo
echo "To be carried over to $crate/Cargo.toml by hand:"
git --no-pager diff "$old" "$new" -- Cargo.toml quinn/Cargo.toml quinn-proto/Cargo.toml
echo
git cherry-pick --no-commit "$after"
