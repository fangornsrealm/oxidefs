#!/usr/bin/perl
use strict;
use warnings;

my $func = "";
while (<STDIN>) {
    if (/^[0-9a-f]+ <(.*)>:/) {
        $func = $1;
    }
    if (/sub\s+\$(0x[0-9a-f]+),%rsp/) {
        my $sz = hex($1);
        if ($sz >= 0x200) {
            printf "  %6d  %s\n", $sz, $func;
        }
    }
}
