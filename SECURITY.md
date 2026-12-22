# Security

## Reporting a vulnerability

Report vulnerabilities privately through GitHub: on the repository's Security tab, choose "Report a vulnerability". Please do not open a public issue for them. Include the version (`usbkvm --version`), what an attacker needs (network access, the setup network, a host connected over USB) and how to reproduce it.

## Security model

UsbKVM gives keyboard and mouse control of the computer it is plugged into, so access to its web UI or APIs is access to that computer.

- The password is optional and unset on a new device. Until it is set in Settings, anyone who can reach the device can use the KVM and set a password of their own.
- With a password, the web UI, the `/kvm` API and the agent API need it (a session cookie or HTTP Basic), and repeated wrong passwords are slowed down per client address.
- The service listens on HTTPS with a self-signed certificate, created on its first start in `/var/lib/usbkvm/cert.pem`. Plain HTTP redirects to HTTPS, except on the setup network.
- The setup network `UsbKVM` is open by default (`--setup-ap-password` sets a WPA2 password). Its clients get only the Wi-Fi setup, which asks for the password once one is set. That page is plain HTTP (a captive portal cannot use the self-signed certificate), so on the open network anyone in range can read what is typed there, the UsbKVM password included; `--setup-ap-password` hides it from everyone who does not have that password.
- Requests for host names other than the device's own get `421` (against DNS rebinding); on the setup network they are redirected to the setup page instead. Requests other than GET and HEAD whose `Origin` names another host or port than `Host` get `403`, and no other site can frame the page.
- The daemon runs as root, because the USB gadget, FunctionFS and NetworkManager need it, with the systemd sandboxing in `systemd/usbkvm.service`.
