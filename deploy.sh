#!/bin/bash
#
# deploy.sh - One-command deployment for axaou-rust to Cloud Run
#
# Usage: ./deploy.sh [dev|prod] [--frontend-only]
# Optional: TFVARS_FILE=/path/to/overrides.tfvars ./deploy.sh ...
#
# This script:
# 1. Ensures Artifact Registry exists (terraform apply -target)
# 2. Builds the frontend (webpack)
# 3. Builds and pushes Docker images to Artifact Registry
# 4. Deploys to Cloud Run via Terraform
#
# Options:
#   --frontend-only   Skip backend build (much faster)
#

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

# Parse arguments
FRONTEND_ONLY=false
ENV="dev"

for arg in "$@"; do
    case $arg in
        --frontend-only)
            FRONTEND_ONLY=true
            ;;
        dev|prod)
            ENV="$arg"
            ;;
    esac
done
PROJECT_ID="aou-neale-gwas-browser"
REGION="us-central1"
TFVARS_INPUT="${TFVARS_FILE:-${ENV}.tfvars}"
if [[ "${TFVARS_INPUT}" = /* ]]; then
    TFVARS_FILE="${TFVARS_INPUT}"
else
    TFVARS_FILE="${SCRIPT_DIR}/infra/cloud-run/${TFVARS_INPUT}"
fi
if [ ! -f "${TFVARS_FILE}" ]; then
    TFVARS_FILE="${SCRIPT_DIR}/infra/cloud-run/${ENV}.tfvars.example"
    if [ -f "${TFVARS_FILE}" ]; then
        echo "Using tracked ${ENV}.tfvars.example; set TFVARS_FILE to use local overrides."
    else
        echo "Error: no Terraform variables found for ${ENV}." >&2
        exit 1
    fi
fi
GIT_SHA=$(git rev-parse --short HEAD 2>/dev/null || echo "unknown")
if [ -n "$(git status --porcelain -- frontend 2>/dev/null)" ]; then
    echo "Warning: frontend/ has uncommitted changes; the image tagged ${GIT_SHA} will include them." >&2
fi
REGISTRY="${REGION}-docker.pkg.dev/${PROJECT_ID}/axaou"

# Extract data version from phenotype-data.toml output_dir
# e.g., "gs://axaou-central/browserv2/analyses/20260202-0942" -> "20260202-0942"
if [ -f "axaou-server/phenotype-data.toml" ]; then
    OUTPUT_DIR=$(grep 'output_dir' axaou-server/phenotype-data.toml | sed 's/.*= *"\(.*\)"/\1/' | head -1)
    DATA_VERSION=$(basename "$OUTPUT_DIR")
    echo "Extracted DATA_VERSION from phenotype-data.toml: ${DATA_VERSION}"
else
    DATA_VERSION="${DATA_VERSION:-unknown}"
    echo "Warning: phenotype-data.toml not found, using DATA_VERSION=${DATA_VERSION}"
fi
export DATA_VERSION
# Push to :latest - Terraform uses docker provider to detect digest changes
FRONTEND_IMAGE="${REGISTRY}/axaou-frontend:latest"
BACKEND_IMAGE="${REGISTRY}/axaou-backend:latest"
DEPLOY_SA="axaou-deploy-sa@${PROJECT_ID}.iam.gserviceaccount.com"

echo "==================================="
echo "Deploying axaou-rust to Cloud Run"
echo "Environment: ${ENV}"
echo "Frontend only: ${FRONTEND_ONLY}"
echo "Data version: ${DATA_VERSION}"
echo "Registry: ${REGISTRY}"
echo "==================================="

# Check prerequisites
if ! command -v docker &> /dev/null; then
    echo "Error: docker is not installed"
    exit 1
fi

if ! command -v terraform &> /dev/null; then
    echo "Error: terraform is not installed"
    exit 1
fi

if ! command -v gcloud &> /dev/null; then
    echo "Error: gcloud is not installed"
    exit 1
fi

# Step 0: Initialize terraform and ensure Artifact Registry exists
echo ""
echo ">>> Initializing Terraform..."
cd infra/cloud-run

if [ ! -d ".terraform" ]; then
    terraform init
fi

# Select workspace (dev uses "default", prod uses "prod")
if [ "$ENV" = "prod" ]; then
    terraform workspace select prod 2>/dev/null || terraform workspace new prod
else
    terraform workspace select default
fi

echo ">>> Ensuring APIs and Artifact Registry exist..."
terraform apply \
    -target=google_project_service.cloudbuild \
    -target=google_project_service.run \
    -target=google_project_service.artifactregistry \
    -target=google_artifact_registry_repository.axaou \
    -auto-approve -var-file="${TFVARS_FILE}"

cd "$SCRIPT_DIR"

# Ensure Docker is authenticated for Artifact Registry
echo ""
echo ">>> Authenticating Docker with Artifact Registry..."
gcloud auth configure-docker ${REGION}-docker.pkg.dev --quiet

# Step 1: Build frontend
echo ""
echo ">>> Building frontend..."
cd frontend
./build.sh
cd ..

# Step 2: Build and push frontend Docker image
echo ""
echo ">>> Building frontend Docker image..."
docker build --platform linux/amd64 \
    -t "${FRONTEND_IMAGE}" \
    -f frontend/Dockerfile \
    frontend/

echo ">>> Tagging frontend image with git SHA: ${GIT_SHA}..."
docker tag "${FRONTEND_IMAGE}" "${REGISTRY}/axaou-frontend:${GIT_SHA}"

echo ">>> Pushing frontend Docker images..."
docker push "${FRONTEND_IMAGE}"
docker push "${REGISTRY}/axaou-frontend:${GIT_SHA}"

# Step 3: Build and push backend Docker image (skip if --frontend-only)
if [ "$FRONTEND_ONLY" = false ]; then
    echo ""
    echo ">>> Building backend Docker image with Cloud Build..."

    # Cloud Build fetches hail-decoder from git during cargo build
    # Use --async to avoid VPC-SC log streaming issues, then poll for completion
    BUILD_OUTPUT=$(gcloud builds submit axaou-server \
        --config=axaou-server/cloudbuild.yaml \
        --substitutions="_IMAGE=${BACKEND_IMAGE},_IMAGE_SHA=${REGISTRY}/axaou-backend:${GIT_SHA},_CACHE_REPO=${REGISTRY}/axaou-backend-cache" \
        --project "${PROJECT_ID}" \
        --timeout=20m \
        --machine-type=e2-highcpu-8 \
        --impersonate-service-account="${DEPLOY_SA}" \
        --async \
        --format='value(id)')

    BUILD_ID="${BUILD_OUTPUT}"
    echo ">>> Cloud Build started: ${BUILD_ID}"
    echo ">>> Logs: https://console.cloud.google.com/cloud-build/builds/${BUILD_ID}?project=${PROJECT_ID}"

    # Poll for build completion
    echo ">>> Waiting for build to complete..."
    while true; do
        STATUS=$(gcloud builds describe "${BUILD_ID}" \
            --project="${PROJECT_ID}" \
            --impersonate-service-account="${DEPLOY_SA}" \
            --format='value(status)' 2>/dev/null)

        case "${STATUS}" in
            SUCCESS)
                echo ">>> Build completed successfully!"
                break
                ;;
            FAILURE|TIMEOUT|CANCELLED|EXPIRED)
                echo ">>> Build failed with status: ${STATUS}"
                exit 1
                ;;
            *)
                echo -n "."
                sleep 10
                ;;
        esac
    done
else
    echo ""
    echo ">>> Skipping backend build (--frontend-only)"
fi

# Step 4: Deploy with Terraform
echo ""
echo ">>> Deploying to Cloud Run with Terraform..."
cd infra/cloud-run

# Pin images to explicit refs: dev and prod share the :latest tags, so a
# :latest digest may not be what this deploy built (or what prod runs).
FRONTEND_IMAGE_REF="${REGISTRY}/axaou-frontend:${GIT_SHA}"
if [ "$FRONTEND_ONLY" = true ]; then
    # Keep whatever backend image is currently live.
    BACKEND_IMAGE_REF=$(gcloud run services describe "axaou-backend-${ENV}" \
        --project="${PROJECT_ID}" --region="${REGION}" \
        --format='value(spec.template.spec.containers[0].image)')
    if [ -z "${BACKEND_IMAGE_REF}" ]; then
        echo "Error: could not read the live backend image for axaou-backend-${ENV}" >&2
        exit 1
    fi
else
    BACKEND_IMAGE_REF="${REGISTRY}/axaou-backend:${GIT_SHA}"
fi
echo ">>> Frontend image: ${FRONTEND_IMAGE_REF}"
echo ">>> Backend image:  ${BACKEND_IMAGE_REF}"

echo ">>> Running Terraform plan..."
terraform plan -var-file="${TFVARS_FILE}" \
    -var="frontend_image_ref=${FRONTEND_IMAGE_REF}" \
    -var="backend_image_ref=${BACKEND_IMAGE_REF}" \
    -out=plan.tfplan

echo ">>> Applying Terraform plan..."
terraform apply plan.tfplan

# Clean up plan file
rm -f plan.tfplan

# Show outputs
echo ""
echo "==================================="
echo "Deployment complete!"
echo "==================================="
echo "Git SHA: ${GIT_SHA}"
terraform output

echo ""
echo "Frontend URL: $(terraform output -raw frontend_url)"

cd "$SCRIPT_DIR"
