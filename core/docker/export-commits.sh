# Prints what an agent changed in its private Git directory: a list with "<object> <name>" lines, an empty line, and
# a pack with objects that the original repository lacks.
# Arguments: the Git directory; a file with the refs it started with, in the same format; and what the pack is for:
#   refs     new and moved refs, each entry of the stash as "stash@{<n>}", and a detached "HEAD"
#   dropped  commits that the agent made and that none of its refs has any more; the list calls each one "dropped"
# The directory's configuration may run the agent's commands, so this runs only in a container without network,
# logins, or workspace, and hbridge does not trust the output.
set -e
export GIT_DIR="$1"
started_with="$2"
now=$(mktemp)
list=$(mktemp)

# The commits in the private directory itself, without those it borrows.
own_commits() {
  own=$(mktemp -d)
  ln -s "$GIT_DIR"/objects/* "$own"
  rm -f "$own/info"
  GIT_OBJECT_DIRECTORY="$own" git cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' |
    sed -n 's/^commit //p'
}

# Prints the newest of each line of dropped commits; its parents come along.
dropped() {
  {
    own_commits
    cut -d ' ' -f 1 "$now" "$started_with" | sed 's/^/^/'
  } | git rev-list --children --stdin | sed -n '/ /!p'
}

git for-each-ref --format='%(objectname) %(refname)' refs/heads refs/tags >"$now"
if ! git symbolic-ref -q HEAD >/dev/null; then
  detached=$(git rev-parse --verify HEAD)
  echo "$detached HEAD" >>"$now"
fi
if git show-ref -q --verify refs/stash; then
  # The ref names only the newest entry. The others are in its log, if the agent did not delete that.
  entries=$(git rev-list -g refs/stash)
  n=0
  for entry in ${entries:-$(git rev-parse refs/stash)}; do
    echo "$entry stash@{$n}" >>"$now"
    n=$((n + 1))
  done
fi

# Status 1 means that nothing changed. Anything else is an error.
grep -vxFf "$started_with" "$now" >"$list" || [ $? -eq 1 ]
dropped | head -n 1000 | sed 's/$/ dropped/' >>"$list"
cat "$list"
echo
if [ "$3" = dropped ]; then
  wanted=$(sed -n 's/ dropped$//p' "$list")
  known=$(cut -d ' ' -f 1 "$started_with" "$now")
else
  wanted=$(sed '/ dropped$/d; s/ .*//' "$list")
  known=$(cut -d ' ' -f 1 "$started_with")
fi
[ -n "$wanted" ] || exit 0
# Git would otherwise compare large files in memory, on every CPU at once, and could exceed the container's limit.
printf '%s\n--not\n%s\n' "$wanted" "$known" |
  git -c pack.threads=2 -c pack.windowMemory=256m -c core.bigFileThreshold=128m \
    pack-objects --revs --thin --delta-base-offset --stdout -q
