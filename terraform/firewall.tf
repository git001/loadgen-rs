##############################################################################
# Firewall – public interface of the workers
#
# The worker-agent has no authentication (docs/distributed-mode.md,
# "Security"). Its port is opened only for var.controller_cidrs; by default
# (empty) it is not opened at all and the controller reaches the workers over
# the private network, which Hetzner Cloud Firewalls do not filter.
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

  dynamic "rule" {
    for_each = length(var.controller_cidrs) > 0 ? [1] : []
    content {
      description = "Allow worker-agent port from the controller only"
      direction   = "in"
      protocol    = "tcp"
      port        = tostring(var.worker_port)
      source_ips  = var.controller_cidrs
    }
  }
}

resource "hcloud_firewall_attachment" "worker" {
  firewall_id = hcloud_firewall.worker.id
  server_ids  = hcloud_server.worker[*].id
}
