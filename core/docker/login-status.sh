# Asks for the login status exactly as the waiting provider would see it: after the image's entrypoint and
# with the environment it left behind. Starts with an empty environment.
# Arguments: environment file written by supervise.sh, directory to ask from, status command.
until [ -e "$1" ]; do sleep 0.01; done
. "$1"
cd "$2" || exit
shift 2
exec "$@"
