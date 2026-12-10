variable "project_id" {
  description = "GCP project ID"
  type        = string
  default     = "aou-neale-gwas-browser"
}

variable "region" {
  description = "GCP region for Cloud Run services"
  type        = string
  default     = "us-central1"
}

variable "env" {
  description = "Environment name (dev, prod)"
  type        = string
  default     = "dev"
}

variable "frontend_image" {
  description = "Frontend Docker image name (without registry prefix)"
  type        = string
  default     = "axaou-frontend"
}

variable "backend_image" {
  description = "Backend Docker image name (without registry prefix)"
  type        = string
  default     = "axaou-backend"
}

variable "min_instances" {
  description = "Minimum number of Cloud Run instances"
  type        = number
  default     = 1
}

variable "max_instances" {
  description = "Maximum number of Cloud Run instances"
  type        = number
  default     = 5
}

variable "clickhouse_url_override" {
  description = "Override ClickHouse URL (e.g., pool LB address). If empty, uses the single VM IP."
  type        = string
  default     = ""
}

# When true, the services are reachable only through the load balancer, so
# Cloud Armor rate limits can't be bypassed via the run.app URLs:
#   - frontend accepts only LB traffic
#   - backend accepts only internal traffic; the frontend reaches it through
#     the VPC (requires Private Google Access on the large-vm-network subnet)
variable "lb_only" {
  type    = bool
  default = false
}

# Full image refs (e.g. ".../axaou-frontend:abc1234"). When empty, the
# current :latest digest is used.
variable "frontend_image_ref" {
  type    = string
  default = ""
}

variable "backend_image_ref" {
  type    = string
  default = ""
}
