#!/usr/bin/env perl

use strict;
use warnings;

my @files = `rg --files -g '*.rs' crates templates`;
my @violations;

for my $file (@files) {
    chomp $file;
    open my $source, '<', $file or die "failed to read $file: $!\n";
    local $/;
    my $contents = <$source>;

    while ($contents =~ /#!?\[\s*(allow|expect)\s*\((.*?)\)\s*\]/sg) {
        my ($attribute, $arguments) = ($1, $2);
        my $prefix = substr($contents, 0, $-[0]);
        my $line = 1 + ($prefix =~ tr/\n//);

        if ($attribute eq 'allow') {
            # The one exception: a lint that fires only on some supported toolchains, where an
            # `expect` would be unfulfilled on the others. The `allow` needs a reason and must sit
            # directly under `#[expect(clippy::allow_attributes, reason = "toolchain-dependent ...")]`.
            my $preceding = substr($prefix, -600);
            my $toolchain_dependent = $preceding =~ /#\[\s*expect\s*\(\s*clippy::allow_attributes\s*,\s*reason\s*=\s*"toolchain-dependent[^\]]*\]\s*$/s;
            if (!$toolchain_dependent || $arguments !~ /\breason\s*=/) {
                push @violations, "$file:$line: use #[expect(..., reason = \"...\")] instead of #[allow(...)]";
            }
        }
        elsif ($arguments !~ /\breason\s*=/) {
            push @violations, "$file:$line: #[expect(...)] must include reason = \"...\"";
        }
    }
}

if (@violations) {
    print "Lint attribute policy violations:\n", join("\n", @violations), "\n";
    exit 1;
}
