<!-- SPDX-FileCopyrightText: 2026 Dávid Sárosi
     SPDX-License-Identifier: AGPL-3.0-only -->

# nucleus on DigitalOcean

> **New in 0.3.1.** `packaging/digitalocean/user-data.sh` sets up nucleus on a Droplet at its first boot: a volume for the data, the signed package, the service on the VPC address.

DigitalOcean's Managed Databases run only DigitalOcean's own engines, so
nucleus runs on a Droplet of yours.  One script, given as the Droplet's
user data, does the setup at its first boot: the data on a Block
Storage volume, nucleus from the signed apt or dnf repository, the
machine's service (`nucleus service install`), reached from the other
Droplets of the VPC and not from the internet.  How it is tested:
`scripts/digitalocean-test.sh` (below).

## A Droplet with nucleus

1. **A volume** (Volumes → Create Volume, or on the Droplet's page):
   its size, the Droplet's region, **Manually Format & Mount** (the
   script formats it — only when it has no filesystem yet), a name, e.g.
   `nucleus-data`.  It can also be made with the Droplet, step 3.
2. **The script**: copy
   [`packaging/digitalocean/user-data.sh`](../packaging/digitalocean/user-data.sh)
   and edit its settings at the top:

   | Setting | Default | |
   |---|---|---|
   | `NUCLEUS_VOLUME` | none | the volume's name: the data on it (none: on the Droplet's own disk) |
   | `NUCLEUS_ADDRESS` | `vpc` | `vpc` (the Droplet's VPC address), `local` (127.0.0.1), `public` (0.0.0.0), or an address |
   | `NUCLEUS_PORT` | 20035 | |
   | `NUCLEUS_VERSION` | the newest | a version, e.g. `0.3.0` |
   | `NUCLEUS_OPTIONS` | none | more options of `nucleus service install` (DOCS.md, "Running as a service") |

3. **The Droplet** (Create → Droplets): Ubuntu 24.04 or Debian 12/13
   (Rocky Linux, AlmaLinux, Fedora and CentOS Stream work too), the
   VPC of the Droplets that will use the database, the volume attached,
   an SSH key; under *Advanced options*, **Add Initialization scripts
   (free)**, and the script pasted there.  With `doctl`:

   ```
   doctl compute droplet create db-1 --region fra1 --size s-2vcpu-4gb \
     --image ubuntu-24-04-x64 --vpc-uuid <vpc> --volumes <volume id> \
     --ssh-keys <key> --user-data-file user-data.sh
   ```

4. **The first password**: the first administrator is `admin`, its
   password random, readable only by root on the Droplet:

   ```
   ssh root@<droplet> cat /etc/nucleus/nucleus.initial-password
   ```

   (A password written into the script would be readable by any program
   on the Droplet, from DigitalOcean's metadata service; change it as
   the file says: `ALTER ROLE admin PASSWORD '…'`.)

5. **A user for the application.**  Administrators log in from the
   Droplet itself only (`superuser_from`, `docs/databases.md`): on it,

   ```
   nucleus sql -h <the Droplet's VPC address>:20035 -U admin \
     -c "CREATE ROLE app LOGIN PASSWORD '…'; CREATE DATABASE app OWNER app"
   ```

   It does what it likes in its own database, and nothing elsewhere.

6. **From another Droplet of the VPC**:
   `nucleus sql -h <the Droplet's VPC address>:20035 -U app -d app`, or
   a driver with the same address, user and database.  For administrators from there too,
   `NUCLEUS_OPTIONS='--superuser-from local,<the VPC's range>'`.

> **Changed in 0.5.0.** `admin` logged in from any address that reached
> the server.

What the script did, and its errors: `/var/log/cloud-init-output.log`.
Run again by hand (`sudo sh user-data.sh`) it applies changed settings
(another address, port, options) and keeps the data.

## The network

- The default, `vpc`: the server listens on the Droplet's private
  address only; the internet cannot reach it whatever the firewall
  says.  Where `ufw` is active, the script allows the port on the VPC's
  interface; `firewalld` (Rocky, AlmaLinux) gets the port opened.
- A **Cloud Firewall** (Networking → Firewalls) in front anyway:
  inbound SSH from where you work, 20035 from the VPC's range or the
  application Droplets' tag.
- `public` (0.0.0.0) only behind such a firewall, and with TLS
  (`modules/tls`): nucleus's protocol is not encrypted without it.
- The PostgreSQL protocol (`--pg-compat`) and the other front ends are
  the server's options, in `/etc/nucleus/nucleus.conf`; then `sudo
  systemctl restart nucleus`.

## The volume

- Mounted at `/var/lib/nucleus` (the service's home; the database in
  `data`), by its UUID in `/etc/fstab` (`nofail`); the service requires
  the mount (`RequiresMountsFor`, a drop-in in
  `/etc/systemd/system/nucleus.service.d/volume.conf`), so a Droplet
  booted without its volume does not start an empty database in the
  directory beneath.
- Made with **Automatically Format & Mount**: the script unmounts it
  from `/mnt/<name>`, comments out DigitalOcean's line in `/etc/fstab`
  and mounts it at `/var/lib/nucleus` — its filesystem kept.
- **Moving the database to a new Droplet** (a larger one, another
  image): stop the service (`sudo systemctl stop nucleus`), detach the
  volume, make the new Droplet with the same script and the volume
  attached.  The volume is not formatted again, and the database keeps
  its users and passwords (no new first password is made).
- Larger: resize the volume in the control panel, then `sudo resize2fs
  /dev/disk/by-id/scsi-0DO_Volume_<name>` (online).

## Backups

- **Volume snapshots** (the volume's page → Take Snapshot, or
  scheduled): a snapshot is as a power cut — the server's recovery
  replays its log at the next start.  Quick, whole-volume, in the same
  region.
- **nucleus's own backups** (DOCS.md §8.30) to **Spaces**, which speaks
  S3: `BACKUP TO 's3://<bucket>/<prefix>'`, incremental, restorable to
  a point in time (`nucleus restore`).  The server takes the Spaces key
  from its environment — a systemd drop-in, the key in a file only root
  reads:

  ```
  # /etc/nucleus/spaces.env (chmod 600)
  AWS_ACCESS_KEY_ID=<Spaces key>
  AWS_SECRET_ACCESS_KEY=<Spaces secret>
  AWS_REGION=fra1
  AWS_ENDPOINT_URL_S3=https://fra1.digitaloceanspaces.com

  # /etc/systemd/system/nucleus.service.d/spaces.conf
  [Service]
  EnvironmentFile=/etc/nucleus/spaces.env
  ```

  then `sudo systemctl daemon-reload && sudo systemctl restart nucleus`.

## Upgrades

From the repository the script set up: `sudo apt update && sudo apt
install --only-upgrade nucleus` (`sudo dnf upgrade nucleus`).  The
service is upgraded in place, its settings and data kept; what a new
release does to a database: [upgrading.md](upgrading.md).  Ubuntu's
unattended upgrades take security updates only, so nucleus is upgraded
when you choose.

## Monitoring

DigitalOcean's metrics agent (the Droplet's *Monitoring* box) shows the
machine; nucleus's own metrics (`--metrics`, Prometheus's format) and
the dashboards and alerts in `monitoring/` show the database.

## How it is tested

`scripts/digitalocean-test.sh <repository URL>` runs the script on a
Linux machine with systemd as on a Droplet's first boot: a loop device
as the volume, a stub of the metadata service naming the VPC address,
the repository given.  It checks the volume formatted and mounted, the
service tied to the mount and listening on the metadata's address, a
first query with the password made; the script run again (nothing
doubled, the data kept); then a new "Droplet" given the same volume,
mounted by DigitalOcean under `/mnt` — not formatted, the table and the
password there.  CI runs it on every push (`package-repos-test.sh`,
against the repositories built from that push's packages, on Ubuntu's
runner); it was run by hand in Ubuntu 24.04 and Rocky Linux 9
containers against the published repository.  A real Droplet: not
tested by CI.
