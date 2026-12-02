# RPM spec template for the Sovereign air-gap payload.
# Build from a connected release builder with:
#   rpmbuild -ba --define "sov_version VERSION" \
#     --define "_topdir /path/to/rpmbuild" sovereign.spec
# The SOURCE0 archive is the same signed payload tarball distributed in the kit.
Name:           sovereign-runtime
Version:        %{?sov_version}%{!?sov_version:0.1.0}
Release:        1%{?dist}
Summary:        Sovereign application runtime with bundled offline Caddy proxy
License:        Proprietary
BuildArch:      %{_arch}
Source0:        sovereign-airgap-payload.tar.gz
Requires:       systemd
Requires:       shadow-utils
Requires:       util-linux
Requires:       coreutils
BuildRequires:  binutils
BuildRequires:  tar

%description
Sovereign application runtime for disconnected/private environments. The
package includes a pinned Caddy reverse proxy and systemd services. Docker or
Podman is optional and must be provisioned separately for container workloads.

%prep
%setup -q -c -T

%build
# No build step: binaries are produced by the signed release pipeline.

%install
mkdir -p %{buildroot}
tar --no-same-owner --no-same-permissions -xzf %{SOURCE0} -C %{buildroot}
case "%{_arch}" in
  x86_64) expected_machine="Advanced Micro Devices X86-64" ;;
  aarch64) expected_machine="AArch64" ;;
  *) echo "Unsupported Sovereign RPM architecture: %{_arch}" >&2; exit 1 ;;
esac
for binary in %{buildroot}/usr/bin/sovereign %{buildroot}/usr/lib/sovereign/bin/caddy; do
  readelf -h "$binary" | grep -F "Machine: $expected_machine" >/dev/null \
    || { echo "Binary architecture mismatch: $binary" >&2; exit 1; }
done

%post
getent group sovereign >/dev/null 2>&1 || groupadd --system sovereign
id sovereign >/dev/null 2>&1 || useradd --system --gid sovereign \
  --home-dir /var/lib/sovereign --create-home --shell /usr/sbin/nologin sovereign
install -d -o sovereign -g sovereign -m 0750 \
  /var/lib/sovereign /var/lib/sovereign-caddy \
  /var/log/sovereign /var/log/sovereign-caddy
chgrp sovereign /etc/sovereign
chmod 0750 /etc/sovereign
for config in /etc/sovereign/sovereign.toml /etc/sovereign/Caddyfile; do
  runuser -u sovereign -- test -r "$config" || exit 1
done
runuser -u sovereign -- env \
  HOME=/var/lib/sovereign-caddy \
  XDG_DATA_HOME=/var/lib/sovereign-caddy/.local/share \
  /usr/lib/sovereign/bin/caddy validate --config /etc/sovereign/Caddyfile || exit 1
systemd-analyze verify /usr/lib/systemd/system/sovereign-caddy.service /usr/lib/systemd/system/sovereign.service || exit 1
systemctl daemon-reload >/dev/null 2>&1 || :

%preun
if [ "$1" -eq 0 ]; then
  systemctl stop sovereign.service sovereign-caddy.service >/dev/null 2>&1 || :
fi

%postun
systemctl daemon-reload >/dev/null 2>&1 || :

%files
/usr/bin/sovereign
/usr/lib/sovereign/bin/caddy
/usr/lib/systemd/system/sovereign.service
/usr/lib/systemd/system/sovereign-caddy.service
%config(noreplace) /etc/sovereign/sovereign.toml
%config(noreplace) /etc/sovereign/Caddyfile
%doc /usr/share/doc/sovereign/air-gapped-install.md
%doc /usr/share/doc/sovereign/CHANGELOG.md
%doc /usr/share/doc/sovereign/docs
/usr/share/sovereign/sovereign.spec
/usr/share/sovereign/SHA256SUMS.payload
/usr/share/sovereign/images

%changelog
* Tue Nov 25 2026 Sovereign Release Engineering <release@sovereignruntime.dev> - 0.1.0-1
- Initial offline runtime package.
