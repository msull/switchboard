#!/bin/sh
# usage: nc.sh <lan-if-name> <live-host-v4> <live-host-fe80> <absent-lan-v4>
# Apple's nc, because a freshly built binary may be refused the LAN.
# `-G` is the connect timeout in seconds; the wall time shows whether the
# kernel gave up before it did.
one() { # label timeout address
  perl -MTime::HiRes=time -e '
    my ($l,$g,$a)=@ARGV; my $s=time; my $o=`/usr/bin/nc -vz -G $g $a 43187 2>&1`; my $d=time-$s;
    my ($r)=$o=~/(succeeded|failed: .*)/; printf "-G %2d %-24s %7.3f s  %s\n",$g,$l,$d,$r//$o' "$1" "$2" "$3"
}
for g in 3 20 45; do
  one "fe80::1 on the LAN if" $g "fe80::1%$1"
  one "unused fe80 on LAN if" $g "fe80::dead:beef%$1"
  one "absent LAN IPv4" $g "$4"
done
one "fe80::1 no zone" 20 fe80::1
one "live fe80 no zone" 20 "$3"
one "live fe80 zoned" 20 "$3%$1"
for i in 1 2 3 4 5 6 7 8 9 10; do one "live IPv4 $i" 3 "$2"; done
