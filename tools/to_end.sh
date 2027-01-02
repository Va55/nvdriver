# For the scripts that run under tools/with_host_lock.py: dev_reload_locked.sh and run_stage8b_locked.sh read this file.

# Runs a command or function that a signal must not end, also one to the whole process group. "exit" makes the subshell
# stay until the command is over: sudo closes the descriptor that holds the lock, the subshell keeps it open, also when
# this script is killed. In a pipeline or $() the shell around this one would still end, so those belong into a function.
to_end() {
    (trap '' INT TERM HUP; "$@"; exit $?)
}
