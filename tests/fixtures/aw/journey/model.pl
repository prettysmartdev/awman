#!/usr/bin/perl
# A Chat Completions server that does what the newest prompt says:
#   JOURNEY SAY <word>            answer "JOURNEY-SAID-<word>"
#   JOURNEY READ <path>           call read_file, then answer "JOURNEY-TOOL-DONE"
#   JOURNEY WRITE <path> <text>   call write_file, then answer "JOURNEY-TOOL-DONE"
#   JOURNEY SHELL <command>       call shell, then answer "JOURNEY-TOOL-DONE"
#   JOURNEY WIDEN <hook>          ask for network access for the hook, then the same
#   JOURNEY CONFIG <hook> <key> <value>   set one of the hook's config keys, then the same
#   JOURNEY SLOW <word>           answer like SAY and never finish the turn
# An answer is one word: aw redraws its line between words, so a terminal
# never holds two of them side by side.
# Every request body is kept in the log directory, numbered in order,
# so a test can prove what aw sent. It listens on loopback and calls nothing.
use strict;
use warnings;
use IO::Socket::INET;

my ($port, $log, $ready) = @ARGV;
$SIG{INT}  = 'IGNORE';    # Ctrl-C is aw's to handle
$SIG{PIPE} = 'IGNORE';    # aw closes a turn it cancels
$SIG{CHLD} = 'IGNORE';
my $server = IO::Socket::INET->new(
    LocalAddr => '127.0.0.1', LocalPort => $port,
    Proto => 'tcp', Listen => 16, ReuseAddr => 1,
) or die "listen: $!";
open my $mark, '>', $ready or die "$ready: $!";
close $mark;

sub quoted {
    my ($text) = @_;
    $text =~ s/([\\"])/\\$1/g;
    return "\"$text\"";
}

sub event {
    my ($client, $delta, $finish) = @_;
    $finish = defined $finish ? "\"$finish\"" : 'null';
    print $client 'data: {"id":"journey","object":"chat.completion.chunk","model":"journey",'
        . "\"choices\":[{\"index\":0,\"delta\":$delta,\"finish_reason\":$finish}]}\n\n";
    $client->flush;
}

while (1) {
    my $client = $server->accept or next;
    my $pid = fork;
    die "fork: $!" unless defined $pid;
    if ($pid) { close $client; next }
    my $length = 0;
    while (my $line = <$client>) {
        $length = $1 if $line =~ /^content-length:\s*(\d+)/i;
        last if $line =~ /^\r?\n$/;
    }
    my $body = '';
    read $client, $body, $length;
    my @kept = glob "$log/*.json";
    my $name = sprintf "%s/%04d.json", $log, @kept + 1;
    if (open my $file, '>', "$name.part") {
        print $file $body;
        close $file;
        rename "$name.part", $name;
    }
    print $client "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    my ($verb, $rest, $after) = ('SAY', 'no directive', '');
    while ($body =~ /JOURNEY (SAY|READ|WRITE|SHELL|WIDEN|CONFIG|SLOW) ([^"\\]*)/g) {
        ($verb, $rest, $after) = ($1, $2, substr $body, pos $body);
    }
    my $answered = $after =~ /"role"\s*:\s*"tool"/;
    my %calls = (
        READ  => sub { ('read_file', '{"path":' . quoted($rest) . '}') },
        WRITE => sub {
            my ($path, $text) = split / /, $rest, 2;
            ('write_file', '{"path":' . quoted($path) . ',"content":' . quoted($text) . '}');
        },
        SHELL => sub { ('shell', '{"command":' . quoted($rest) . '}') },
        WIDEN => sub {
            my $grant = 'http = ["widened.invalid:443"]';
            ('manifest_set_permissions', '{"hook":' . quoted($rest) . ',"toml":' . quoted($grant) . '}');
        },
        CONFIG => sub {
            my ($hook, $key, $value) = split / /, $rest, 3;
            ('manifest_set_config', '{"hook":' . quoted($hook) . ',"key":' . quoted($key)
                . ',"value":' . quoted($value) . '}');
        },
    );
    if ($calls{$verb} && !$answered) {
        my ($tool, $arguments) = $calls{$verb}->();
        event($client, '{"role":"assistant","tool_calls":[{"index":0,"id":"call_' . "$$" . '",'
            . '"type":"function","function":{"name":' . quoted($tool)
            . ',"arguments":' . quoted($arguments) . '}}]}');
        event($client, '{}', 'tool_calls');
    } else {
        event($client, '{"role":"assistant","content":'
            . quoted($calls{$verb} ? 'JOURNEY-TOOL-DONE' : "JOURNEY-SAID-$rest") . '}');
        if ($verb eq 'SLOW') {
            # aw shows a word once the next one begins.
            event($client, '{"content":" and"}');
            sleep 120;
            exit 0;
        }
        event($client, '{}', 'stop');
    }
    print $client "data: [DONE]\n\n";
    close $client;
    exit 0;
}
