# A container that stands in for the Pi in the tests of `deploy.rs`: the scripts under test run
# against real files, links and processes; systemctl, the API and the daemon are the fakes below.
set -eu
www=/usr/share/usbkvm/www
unit=/etc/systemd/system/usbkvm.service
saved=/usr/local/lib/usbkvm/usbkvm.prev
mkdir -p /fake /etc/systemd/system

# The daemon: build "old" or "new". It holds no descriptor of whoever started it (the re-plug
# lock), and on SIGUSR2 it runs the installed build in the same process.
cat > /fake/usbkvm.c <<'EOC'
#define _GNU_SOURCE
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
	if (argc > 1 && (!strcmp(argv[1], "--version") || !strcmp(argv[1], "--self-test"))) return puts(BUILD) < 0;
	sigset_t set;
	int sig;
	sigemptyset(&set);
	sigaddset(&set, SIGUSR2);
	sigprocmask(SIG_BLOCK, &set, NULL);
	closefrom(3);
	close(creat("/run/ready", 0644));
	sigwait(&set, &sig);
	return execv("/usr/bin/usbkvm", argv);
}
EOC
gcc -DBUILD='"old"' -o /fake/old /fake/usbkvm.c
gcc -DBUILD='"new"' -o /fake/new /fake/usbkvm.c

fake() {
	{ echo '#!/bin/sh'; cat; } > "/fake/bin/$1"
	chmod +x "/fake/bin/$1"
}
mkdir /fake/bin
fake sudo <<'EOC'
exec "$@"
EOC
fake journalctl < /dev/null
fake sysctl < /dev/null
# Waiting takes no time; what happens meanwhile is in /fake/while-waiting, once.
fake sleep <<'EOC'
[ ! -e /fake/while-waiting ] || { mv /fake/while-waiting /fake/waited; . /fake/waited; }
EOC
# The API: always up, with the display enabled. Keeps the configuration it got (the password).
fake curl <<'EOC'
cat > /fake/curl-config
case "$*" in
*/kvm/viewer_bg.wasm*) cat /usr/share/usbkvm/www/kvm/viewer_bg.wasm ;;
*/api/agent/*) printf '{"display_enabled":true}\n200' ;;
*) printf 200 ;;
esac
EOC
# The service: each start switches the web UI and records its unit as ExecStartPre does. It
# restarts in place only with /fake/in-place.
fake systemctl <<'EOC'
www=/usr/share/usbkvm/www
unit=/etc/systemd/system/usbkvm.service
ready() { until [ -e /run/ready ]; do /usr/bin/sleep 0.01; done; }
start() {
	echo start >> /fake/starts
	[ ! -L $www.next ] || mv -T $www.next $www
	cp $unit /run/usbkvm.service
	wc -l < /fake/starts | tee /run/usbkvm.invocation > /run/usbkvm.local.invocation
	rm -f /run/ready
	/usr/bin/usbkvm --attach --web-dir $www < /dev/null > /dev/null 2>&1 &
	echo $! > /fake/pid
	ready
}
case "$*" in
"show -P MainPID usbkvm") cat /fake/pid ;;
"show -P InvocationID usbkvm") wc -l < /fake/starts ;;
"show -P FragmentPath usbkvm") echo $unit ;;
"start usbkvm") start ;;
"restart usbkvm") kill "$(cat /fake/pid)"; start ;;
"reload usbkvm")
	[ -e /fake/in-place ] || exit 1
	rm /run/ready
	kill -USR2 "$(cat /fake/pid)"
	ready
	[ ! -L $www.next ] || mv -T $www.next $www
	echo "taken over $(cat /fake/pid)" > /run/usbkvm.restart
	;;
esac
EOC
PATH=/fake/bin:$PATH

# Uploads build $1 (a file) with the units, as `cargo xtask deploy` does.
stage() {
	rm -rf ~/.usbkvm-deploy
	mkdir ~/.usbkvm-deploy
	cp "$1" ~/.usbkvm-deploy/usbkvm
	for u in $UNITS; do echo new > ~/.usbkvm-deploy/"$u"; done
}
# Uploads the web UI "$2" as release $1, as `cargo xtask deploy --web` does.
upload_web() {
	mkdir -p "/usr/share/usbkvm/web/$1/kvm"
	echo "$2" > "/usr/share/usbkvm/web/$1/kvm/viewer_bg.wasm"
}
# Fails unless this is what the Pi runs and serves, after this many starts of the service (each
# one re-plugs USB).
expect() {
	got="build $("/proc/$(cat /fake/pid)/exe" --version), unit $(cat $unit), web UI $(cat $www/kvm/viewer_bg.wasm 2>/dev/null || echo embedded), starts $(wc -l < /fake/starts)"
	[ "$got" = "$1" ] || { echo "expected: $1"; echo "got:      $got"; exit 1; }
}

# A Pi as `cargo xtask prepare-sd` leaves it, running the old build and its embedded web UI.
cp /fake/old /usr/bin/usbkvm
echo old > $unit
systemctl start usbkvm
