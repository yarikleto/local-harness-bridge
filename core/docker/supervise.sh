# Starts one provider inside the agent container and ties its lifetime to hbridge.
# Arguments: environment file, prompt size in bytes, paths the agent needs as "read:PATH" or "write:PATH", "--",
# provider command.
# Stdin carries the prompt and then stays open. End of file means hbridge is gone.
exec 3<&0
# The image's entrypoint is done, and the provider will inherit this environment. The login check waits
# for this file and runs in the same environment; see login-status.sh.
(umask 077 && export -p >"$1.part" && mv "$1.part" "$1") || {
  echo "hbridge: could not write $1, which the login check needs" >&2
  exit 126
}
prompt=$(mktemp) || exit 126
head -c "$2" <&3 >"$prompt"
rm -f "$1"
# A shorter prompt means the launch was abandoned before the provider was released.
[ "$(wc -c <"$prompt")" -eq "$2" ] || exit 126
# The open file outlives its name, so no prompt stays behind if the user mounted a host directory here.
exec 4<"$prompt"
rm -f "$prompt"
shift 2
while [ "$1" != -- ]; do
  path=${1#*:}
  case $1 in
    read:*)
      need=readable
      [ -r "$path" ] && [ -x "$path" ]
      ;;
    write:*)
      need=writable
      [ -w "$path" ]
      ;;
  esac || {
    echo "hbridge: $path is not $need by the agent (uid $(id -u))" >&2
    exit 126
  }
  shift
done
shift
# The provider replaces this shell below, so $$ is its process ID. The container ends when it exits.
{
  cat <&3
  kill -TERM $$
  sleep 3
  kill -KILL $$
} >/dev/null 2>&1 &
exec "$@" <&4 3<&- 4<&-
