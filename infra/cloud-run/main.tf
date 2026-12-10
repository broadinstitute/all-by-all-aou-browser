terraform {
  backend "gcs" {
    bucket = "axaou-browser-tf"
    prefix = "tf/cloud-run"
  }
  required_providers {
    google = {
      source  = "hashicorp/google"
      version = "~> 5.0"
    }
  }
}

provider "google" {
  project = var.project_id
  region  = var.region
}

locals {
  registry_prefix = "${var.region}-docker.pkg.dev/${var.project_id}/${google_artifact_registry_repository.axaou.repository_id}"
}

# Fetch current digest of :latest tags via gcloud - triggers redeploy when images change.
# Skipped when an explicit image ref is given (deploy.sh pins images to git SHA tags,
# since dev and prod share the :latest tags).
data "external" "frontend_digest" {
  count = var.frontend_image_ref == "" ? 1 : 0
  program = ["bash", "-c", <<-EOF
    DIGEST=$(gcloud artifacts docker images describe \
      ${local.registry_prefix}/${var.frontend_image}:latest \
      --format='value(image_summary.digest)' 2>/dev/null)
    echo "{\"digest\": \"$DIGEST\"}"
  EOF
  ]
}

data "external" "backend_digest" {
  count = var.backend_image_ref == "" ? 1 : 0
  program = ["bash", "-c", <<-EOF
    DIGEST=$(gcloud artifacts docker images describe \
      ${local.registry_prefix}/${var.backend_image}:latest \
      --format='value(image_summary.digest)' 2>/dev/null)
    echo "{\"digest\": \"$DIGEST\"}"
  EOF
  ]
}

locals {
  # Reference images by digest so Terraform detects changes
  frontend_image = var.frontend_image_ref != "" ? var.frontend_image_ref : "${local.registry_prefix}/${var.frontend_image}@${data.external.frontend_digest[0].result.digest}"
  backend_image  = var.backend_image_ref != "" ? var.backend_image_ref : "${local.registry_prefix}/${var.backend_image}@${data.external.backend_digest[0].result.digest}"
}

# Reference the existing VPC network (shared with clickhouse-vm)
data "google_compute_network" "vpc_network" {
  name    = "large-vm-network"
  project = var.project_id
}

# Get ClickHouse VM internal IP (full dataset instance).
# Skipped when clickhouse_url_override is set (the original VM no longer exists).
data "google_compute_instance" "clickhouse_vm" {
  count   = var.clickhouse_url_override == "" ? 1 : 0
  name    = "axaou-clickhouse-1"
  zone    = "us-central1-a"
  project = var.project_id
}

locals {
  clickhouse_url = var.clickhouse_url_override != "" ? var.clickhouse_url_override : "http://${data.google_compute_instance.clickhouse_vm[0].network_interface[0].network_ip}:8123"
}
