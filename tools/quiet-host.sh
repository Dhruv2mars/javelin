#!/usr/bin/env bash
# Runs one timing probe or benchmark with the host to itself, or refuses to report a timing.
# Timings taken while another agent's workload runs on the same machine are noise, so every
# probe and bench script that prints a timing runs through this:
#
#   tools/quiet-host.sh COMMAND [ARGS...]
#
# It refuses, exit 75 and "host busy: ..." on stderr, without running COMMAND when another
# timing run holds the host lock, the 1-minute load average is above the limit, or the load
# cannot be read. Otherwise COMMAND replaces this process and keeps the lock until it and
# every process it started have exited. The probe holds the lock on fd 200: a probe must not
# close or reuse that fd (it can reuse any other, fd 3 included).
#
#   JAVELIN_QUIET_MAX_LOAD  load average limit (default: the number of CPUs)
#   JAVELIN_QUIET_WAIT      seconds to wait for the lock and a quiet host before refusing (0)
#   JAVELIN_QUIET_LOCK      the lock file (default /tmp/javelin-timing.lock, one per host)
#
# The lock is flock(2) on that file (a regular file, never followed through a symlink), which the kernel drops when its holders exit, so a dead
# run leaves no lock behind. macOS has no flock(1); Perl, on macOS and Linux, has flock.
set -euo pipefail
if (( $# == 0 )); then echo "usage: tools/quiet-host.sh COMMAND [ARGS...]" >&2; exit 64; fi
max_load=${JAVELIN_QUIET_MAX_LOAD:-$(getconf _NPROCESSORS_ONLN)}
exec perl -e '
use strict; use warnings; use Fcntl qw(:flock O_RDONLY O_CREAT O_NOFOLLOW O_NONBLOCK); use POSIX ();
my ($max, @cmd) = @ARGV;
my $lock = $ENV{JAVELIN_QUIET_LOCK} // "/tmp/javelin-timing.lock";
my $deadline = time + ($ENV{JAVELIN_QUIET_WAIT} // 0);
sub refuse { print STDERR "host busy: $_[0]; no timing reported\n"; exit 75 }
sub busy { refuse($_[0]) if time >= $deadline; sleep 1 }
sub load {
  if (open(my $f, "<", "/proc/loadavg")) { my $l = <$f> // ""; return $l =~ /^([0-9]+\.[0-9]+) / ? $1 : undef }
  my $l = qx(LC_ALL=C sysctl -n vm.loadavg 2>/dev/null);
  return $? == 0 && $l =~ /^\{ ([0-9]+\.[0-9]+) / ? $1 : undef;
}
# No symlinks, no blocking on a FIFO, and nothing written: the fixed path in /tmp is open to every user.
sysopen(my $fh, $lock, O_RDONLY | O_CREAT | O_NOFOLLOW | O_NONBLOCK, 0644) or refuse("cannot open $lock: $!");
-f $fh or refuse("$lock is not a regular file");
while (1) {
  if (!flock($fh, LOCK_EX | LOCK_NB)) {
    busy("another timing run holds $lock"); next;
  }
  my $now = load() // refuse("cannot read the load average");
  last if $now <= $max;
  flock($fh, LOCK_UN);
  busy("load average $now is above $max");
}
# Pass the lock on at fd 200 (dup2 clears close-on-exec), off the low fds a probe may reuse; the
# kernel keeps the lock while any copy of the descriptor stays open.
defined POSIX::dup2(fileno($fh), 200) or refuse("cannot pass the lock on: $!");
close($fh);
exec { $cmd[0] } @cmd or do { print STDERR "cannot run $cmd[0]: $!\n"; exit 127 };
' -- "$max_load" "$@"
