# Rust backend (axaou-server) - internal service
resource "google_cloud_run_v2_service" "backend" {
  name     = "axaou-backend-${var.env}"
  location = var.region
  project  = var.project_id
  ingress  = var.lb_only ? "INGRESS_TRAFFIC_INTERNAL_ONLY" : "INGRESS_TRAFFIC_ALL"

  template {
    service_account = data.google_service_account.backend_sa.email

    scaling {
      min_instance_count = var.min_instances
      max_instance_count = var.max_instances
    }

    # VPC access for ClickHouse connectivity
    vpc_access {
      network_interfaces {
        network    = data.google_compute_network.vpc_network.name
        subnetwork = data.google_compute_network.vpc_network.name
      }
      egress = "PRIVATE_RANGES_ONLY"
    }

    containers {
      image = local.backend_image

      ports {
        container_port = 8080
      }

      env {
        name  = "CLICKHOUSE_URL"
        value = local.clickhouse_url
      }

      env {
        name  = "RUST_LOG"
        value = "info"
      }

      resources {
        limits = {
          cpu    = "8"
          memory = "32Gi"
        }
      }

      startup_probe {
        http_get {
          path = "/api/health"
        }
        initial_delay_seconds = 0
        timeout_seconds       = 1
        period_seconds        = 2
        failure_threshold     = 60
      }

      liveness_probe {
        http_get {
          path = "/api/health"
        }
        timeout_seconds   = 3
        period_seconds    = 30
        failure_threshold = 3
      }
    }
  }

  traffic {
    type    = "TRAFFIC_TARGET_ALLOCATION_TYPE_LATEST"
    percent = 100
  }
}
