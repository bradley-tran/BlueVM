# Sourced by the initramfs before casper runs. Without threads= every squashfs
# mount shares one decompressor, whatever the number of virtual CPUs.
mount() {
	if [ "$1 $2" = "-t squashfs" ] && [ $# -gt 2 ]; then
		shift 2
		command mount -t squashfs -o threads=multi "$@" ||
			command mount -t squashfs "$@"
	else
		command mount "$@"
	fi
}
echo '/scripts/init-bottom/bluevm "$@"' >>/scripts/init-bottom/ORDER
