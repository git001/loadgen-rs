##############################################################################
# Firewall – Allow SSH + worker-agent port from anywhere
#
# WARNING: the worker-agent has no authentication. With these rules anyone on
# the internet can use the workers to send load to any target. Restrict
# source_ips to your controller's address, or remove the worker-port rule when
# the controller reaches the workers over the private network (Hetzner Cloud
# Firewalls filter the public interface only). See docs/distributed-mode.md,
# "Security".
##############################################################################

resource "hcloud_firewall" "worker" {
  name = "${var.label_prefix}-worker-fw"

  rule {
    description = "Allow SSH"
    direction   = "in"
    protocol    = "tcp"
    port        = "22"
    source_ips  = ["0.0.0.0/0", "::/0"]
  }

  rule {
    description = "Allow worker-agent port"
    direction   = "in"
    protocol    = "tcp"
    port        = tostring(var.worker_port)
    source_ips  = ["0.0.0.0/0", "::/0"]
  }
}

resource "hcloud_firewall_attachment" "worker" {
  firewall_id = hcloud_firewall.worker.id
  server_ids  = hcloud_server.worker[*].id
}
