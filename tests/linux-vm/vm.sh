#!/usr/bin/env bash
# Two small Alpine Linux VMs for testing the host side against a real QEMU, one with BIOS
# and one with UEFI. They live in target/linux-vm and in a libvirt session of their own, so
# they meet neither the user's VMs nor the user's qemu-mcp.
#
#   tests/linux-vm/vm.sh build            download Alpine, set it up, define both VMs
#   tests/linux-vm/vm.sh reset            define both VMs anew, with fresh disks
#   tests/linux-vm/vm.sh test [FILTER]    run the tests that need them
#   tests/linux-vm/vm.sh do COMMAND ...   run something in the environment of the tests
#   tests/linux-vm/vm.sh clean            remove everything but the download
#
# Needs: KVM, libvirt with QEMU, passt, OVMF, xorriso, ssh-keygen and a static glibc.
set -euo pipefail

IMAGE=alpine-3.25.1-x86_64-tiny-r0.qcow2
URL=https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/cloud/$IMAGE
SHA512=b5a7672d0198ae33c8681652b58157a0ecb8b6d6731dff01cdda280df0279c96f51a85474b59fecd06d31e680159929d4bb526619eaa90f04aaf74c27cf51849
VMS=(qemu-mcp-test-bios qemu-mcp-test-uefi)

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$here/../.." && pwd)
state=${CARGO_TARGET_DIR:-$root/target}/linux-vm
# Paths of sockets may have 107 bytes at most, so everything is reached through a short link.
short=${XDG_RUNTIME_DIR:-/tmp}/qmt-$(printf %s "$state" | cksum | cut -c1-6)

mkdir -p "$state"/{download,iso,run,config,cache,data,state}
chmod 700 "$state/run"
ln -sfnT "$state" "$short"

in_test_env() {
    env -u DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR="$short/run" XDG_CONFIG_HOME="$short/config" \
        XDG_CACHE_HOME="$short/cache" XDG_DATA_HOME="$short/data" XDG_STATE_HOME="$short/state" \
        QEMU_MCP_CONFIG="$short/config.toml" QEMU_MCP_TEST_DIR="$short" "$@"
}

virsh() { in_test_env virsh -q -c qemu:///session "$@"; }

build_helper() {
    local target=x86_64-unknown-linux-gnu
    RUSTFLAGS='-C target-feature=+crt-static' cargo build --release --locked --quiet --manifest-path "$root/Cargo.toml" \
        --target $target -p qemu-mcp-test-helper
    cp "$state/../$target/release/qemu-mcp-test-helper" "$state/helper"
}

# Boots the image once with a disk that holds its instructions.
make_base() {
    local image=$state/download/$IMAGE
    [[ -f $image ]] || curl -fL --progress-bar -o "$image" "$URL"
    sha512sum --quiet -c <<< "$SHA512  $image"
    [[ -f $state/key ]] || ssh-keygen -q -t ed25519 -N '' -C qemu-mcp-test -f "$state/key"
    build_helper

    printf 'instance-id: qemu-mcp-test\nlocal-hostname: qemu-mcp-test\n' > "$state/meta-data"
    xorriso -as mkisofs -quiet -V cidata -J -R -graft-points -o "$state/iso/seed.iso" "user-data=$here/provision.sh" \
        "meta-data=$state/meta-data" "helper=$state/helper" "key.pub=$state/key.pub"
    cp --reflink=auto "$image" "$state/base.part"
    qemu-img resize -q "$state/base.part" 3G
    rm -f "$state/build.log"
    timeout 600 qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp 2 -m 512 -display none -no-reboot \
        -drive "file=$state/base.part,if=virtio,format=qcow2,discard=unmap" \
        -drive "file=$state/iso/seed.iso,if=virtio,format=raw,readonly=on" \
        -nic user,model=virtio-net-pci -serial "file:$state/build.log"
    if ! grep -q '^The test VM is ready' "$state/build.log"; then
        echo "The VM could not be set up. Look at $state/build.log" >&2
        exit 1
    fi
    mv "$state/base.part" "$state/base.qcow2"
    # The new system has another host key.
    rm -f "$state/data/qemu-mcp/known_hosts"
}

define() {
    local name=$1 os smm='' disk bus card port
    if [[ $name == *-uefi ]]; then
        os="<os firmware='efi'><type arch='x86_64' machine='q35'>hvm</type>"
        os+="<firmware><feature enabled='no' name='enrolled-keys'/><feature enabled='yes' name='secure-boot'/></firmware>"
        os+="<loader format='raw'/><nvram format='raw'/></os>"
        smm="<smm state='on'/>" disk=sda bus=sata card=e1000e port=20023
    else
        os="<os><type arch='x86_64' machine='pc'>hvm</type></os>"
        disk=vda bus=virtio card=virtio port=20022
    fi
    remove "$name"
    cp --reflink=auto "$state/base.qcow2" "$state/$name.qcow2"
    cp "$state/iso/seed.iso" "$state/$name-ro.img"
    sed -e "s|@OS@|$os|; s|@SMM@|$smm|; s|@NAME@|$name|g; s|@DIR@|$short|g; s|@DISK@|$disk|; s|@BUS@|$bus|" \
        -e "s|@CARD@|$card|; s|@PORT@|$port|" "$here/domain.xml" > "$state/$name.xml"
    virsh define "$state/$name.xml"
}

# Takes a VM away with everything it left behind.
remove() {
    virsh destroy "$1" 2> /dev/null || true
    virsh undefine "$1" --managed-save --snapshots-metadata --nvram 2> /dev/null || true
    rm -f "$state/$1"[.-]*
}

write_config() {
    local ssh="channel = \"ssh\", user = \"root\", key = \"$short/key\", host = \"127.0.0.1\""
    cat > "$state/config.toml" <<END
[defaults]
min_free_ram_gb = 0.5
idle_save_minutes = 60

# "windows", because the helper only exists for Windows guests; the one in the test VM
# speaks the same protocol.
[vm.bios]
uri = "qemu:///session"
domain = "qemu-mcp-test-bios"
confirm = { actions = [] }

[vm.uefi]
uri = "qemu:///session"
domain = "qemu-mcp-test-uefi"
confirm = { actions = [] }

# A QEMU that the test starts itself.
[vm.plain]
backend = "qmp"
socket = "$short/plain.qmp"
os = "linux"
guest = { $ssh, port = 20024 }
END
    # Other ways into the first VM. One config names a VM only once.
    printf '[vm.%s]\nuri = "qemu:///session"\ndomain = "qemu-mcp-test-bios"\nos = "linux"\n' agent > "$state/agent.toml"
    printf '[vm.%s]\nuri = "qemu:///session"\ndomain = "qemu-mcp-test-bios"\nos = "linux"\nguest = { %s, port = 20022 }\n' \
        ssh "$ssh" > "$state/ssh.toml"
}

case ${1:-} in
    build)
        make_base
        write_config
        for name in "${VMS[@]}"; do define "$name"; done
        ;;
    reset)
        write_config
        for name in "${VMS[@]}"; do define "$name"; done
        ;;
    test)
        in_test_env cargo test --locked --manifest-path "$root/Cargo.toml" -p qemu-mcp-core --test linux_vm -- \
            --ignored --test-threads=1 --nocapture "${@:2}"
        ;;
    do) in_test_env "${@:2}" ;;
    clean)
        for name in "${VMS[@]}"; do remove "$name"; done
        find "$state" -mindepth 1 -maxdepth 1 ! -name download -exec rm -rf {} +
        rm -f "$short"
        ;;
    *)
        sed -n '2,/^set /{/^#/s/^# \{0,1\}//p}' "${BASH_SOURCE[0]}"
        exit 2
        ;;
esac
