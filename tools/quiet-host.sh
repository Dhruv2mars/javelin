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
# every process it started have exited.
#
#   JAVELIN_QUIET_MAX_LOAD  load average limit (default: the number of CPUs)
#   JAVELIN_QUIET_WAIT      seconds to wait for the lock and a quiet host before refusing (0)
#   JAVELIN_QUIET_LOCK      the lock file (default /tmp/javelin-timing.lock, one per host)
#
# The lock is flock(2) on that file, which the kernel drops when its holders exit, so a dead
# run leaves no lock behind. macOS has no flock(1); Perl, on macOS and Linux, has flock.
set -euo pipefail
if (( $# == 0 )); then echo "usage: tools/quiet-host.sh COMMAND [ARGS...]" >&2; exit 64; fi
max_load=${JAVELIN_QUIET_MAX_LOAD:-$(getconf _NPROCESSORS_ONLN)}
exec perl -e '
use strict; use warnings; use Fcntl qw(:flock F_SETFD);
my ($max, @cmd) = @ARGV;
my $lock = $ENV{JAVELIN_QUIET_LOCK} // "/tmp/javelin-timing.lock";
my $deadline = time + ($ENV{JAVELIN_QUIET_WAIT} // 0);
sub refuse { print STDERR "host busy: $_[0]; no timing reported\n"; exit 75 }
sub busy { refuse($_[0]) if time >= $deadline; sleep 1 }
sub load {
  my $line;
  if (open(my $f, "<", "/proc/loadavg")) { $line = <$f> }
  else { $line = qx(sysctl -n vm.loadavg 2>/dev/null) }
  return defined $line && $line =~ /([0-9]+(?:\.[0-9]+)?)/ ? $1 : undef;
}
open(my $fh, "+>>", $lock) or refuse("cannot open $lock: $!");
while (1) {
  if (!flock($fh, LOCK_EX | LOCK_NB)) {
    seek($fh, 0, 0); my $owner = <$fh> // "?"; chomp $owner;
    busy("another timing run (PID $owner) holds $lock"); next;
  }
  my $now = load() // refuse("cannot read the load average");
  last if $now <= $max;
  flock($fh, LOCK_UN);
  busy("load average $now is above $max");
}
truncate($fh, 0); syswrite($fh, "$$\n");
fcntl($fh, F_SETFD, 0) or refuse("cannot pass the lock on: $!");
exec { $cmd[0] } @cmd or do { print STDERR "cannot run $cmd[0]: $!\n"; exit 127 };
' -- "$max_load" "$@"
