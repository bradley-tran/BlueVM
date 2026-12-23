#!/bin/sh
# Adds the BlueVM helpers to the live session, whose root is a RAM overlay.
# Nothing here reaches the installed system.
[ "$1" = prereqs ] && exit 0
cd "${rootmnt:?}" || exit 0
mkdir -p usr/lib/bluevm/bin etc/systemd/system/multi-user.target.wants
cp /bluevm/install.py usr/lib/bluevm/install.py
cp /bluevm/unattended-upgrades usr/lib/bluevm/bin/unattended-upgrades
chmod 755 usr/lib/bluevm/bin/unattended-upgrades
cp /bluevm/mount.squashfs usr/sbin/mount.squashfs
chmod 755 usr/sbin/mount.squashfs
cp /bluevm/install.service etc/systemd/system/bluevm-install.service
ln -sf ../bluevm-install.service etc/systemd/system/multi-user.target.wants/
# The live GNOME session ignores its stop request, which holds up the restart
# that ends an installation for the default 90 seconds.
mkdir -p etc/systemd/system.conf.d
printf '[Manager]\nDefaultTimeoutStopSec=10s\n' >etc/systemd/system.conf.d/bluevm.conf
exit 0
