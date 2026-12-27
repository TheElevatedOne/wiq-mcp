#!/bin/sh
# Runs once as root inside the new VM, as the user data of tiny-cloud. `vm.sh` waits for the
# power-off at the end and looks for the last line in the log of the serial port.
exec > /dev/ttyS0 2>&1
set -ex

mount -o ro "$(findfs LABEL=cidata)" /mnt
install -m 755 /mnt/helper /usr/local/bin/qemu-mcp-test-helper
install -d -m 700 /root/.ssh
install -m 600 /mnt/key.pub /root/.ssh/authorized_keys
umount /mnt
# sshd refuses accounts that are locked.
echo "root:*" | chpasswd -e

# The address is still being negotiated at this moment.
for _ in $(seq 60); do
    ip route | grep -q ^default && break
    sleep 1
done
apk add qemu-guest-agent python3 findutils procps
rc-update add qemu-guest-agent default
rc-update add sshd default
rc-update del tiny-cloud-boot boot || true
for step in early main final; do rc-update del "tiny-cloud-$step" default || true; done

# The helper runs again after it was killed. The first console has a shell without a login.
printf '#!/bin/sh\nexec login -f root\n' > /usr/local/bin/autologin
chmod 755 /usr/local/bin/autologin
sed -i '/^tty1:/d' /etc/inittab
cat >> /etc/inittab <<'END'
tty1::respawn:/sbin/getty -n -l /usr/local/bin/autologin 38400 tty1
::respawn:/usr/local/bin/qemu-mcp-test-helper
END
printf 'usbhid\nxhci_pci\nvirtio_gpu\nvirtio_console\n' > /etc/modules-load.d/qemu-mcp-test.conf

sync
echo "The test VM is ready."
poweroff
