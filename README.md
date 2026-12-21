# Njalla Webhook Provider for External-DNS

A high-performance Rust-based webhook provider that enables [external-dns](https://github.com/kubernetes-sigs/external-dns) to manage DNS records on [Njalla](https://njal.la) domains.

## 🚀 Features

- **Written in Rust** - Fast, safe, and memory-efficient
- **Full Njalla API Support** - Complete integration with Njalla's JSON-RPC 2.0 API
- **External-DNS Compatible** - Implements the official webhook provider specification
- **Production Ready** - Used in production Kubernetes clusters
- **Docker & Kubernetes Native** - Non-root container images
- **Comprehensive Logging** - Structured logging with configurable levels
- **High Performance** - Async/await with Tokio for concurrent operations
- **Domain Filtering** - Control which domains can be managed
- **Health Checks** - Built-in liveness and readiness probes

## 📋 Table of Contents

- [Quick Start](#quick-start)
- [Installation](#installation)
  - [Docker](#using-docker)
  - [Kubernetes](#kubernetes-deployment)
  - [From Source](#from-source)
- [Configuration](#configuration)
- [External-DNS Integration](#external-dns-integration)
- [API Documentation](#api-documentation)
- [Troubleshooting](#troubleshooting)
- [Development](#development)

## Quick Start

### Prerequisites

1. **Njalla API Token**: Get your API token from [njal.la/settings/api/](https://njal.la/settings/api/)
2. **Domain**: Have at least one domain registered with Njalla
3. **Kubernetes Cluster** (optional): For Kubernetes deployment

### Fastest Setup

```bash
# Create a private network shared with external-dns
docker network create external-dns

# Run with Docker
docker run -d \
  -e NJALLA_API_TOKEN=your-token-here \
  -e DOMAIN_FILTER=yourdomain.com \
  --network external-dns \
  ghcr.io/douglaz/njalla-webhook:latest
```

## Installation

### Using Docker

```bash
# Pull the latest image
docker pull ghcr.io/douglaz/njalla-webhook:latest

# Run on the same private network as external-dns
docker run -d \
  --name njalla-webhook \
  -e NJALLA_API_TOKEN=your-token-here \
  -e DOMAIN_FILTER=example.com,example.org \
  -e WEBHOOK_HOST=all \
  -e WEBHOOK_PORT=8888 \
  -e RUST_LOG=info \
  --network external-dns \
  ghcr.io/douglaz/njalla-webhook:latest

# Check logs
docker logs njalla-webhook
```

### Using Docker Compose

With `docker-compose.yml`, set `NJALLA_API_TOKEN` in your environment or Compose
`.env` file before running `docker compose up -d`. To opt into a zone allowlist,
set `DOMAIN_FILTER=example.com,example.org` in the same place. Leave the variable
unset or empty to manage all domains in your Njalla account.

Compose binds the webhook to all container interfaces by default and publishes
it on host loopback. Use `WEBHOOK_HOST` and `WEBHOOK_PORT` to override the
container listener and `WEBHOOK_EXTERNAL_PORT` to change the published host port.
For the published port to work, the container listener must be reachable on
its container network interface.

### From Source

```bash
# Clone the repository
git clone https://github.com/douglaz/njalla-webhook
cd njalla-webhook

# Using Cargo
cargo build --release
./target/release/njalla-webhook

# Using Nix
nix build
./result/bin/njalla-webhook
```

## Configuration

### Environment Variables

| Variable | Description | Default | Required |
|----------|-------------|---------|----------|
| `NJALLA_API_TOKEN` | Your Njalla API token from njal.la/settings/api/ | - | ✅ Yes |
| `WEBHOOK_HOST` | Bind address, `loopback`, or `all` | `loopback` (`all` in the images) | No |
| `WEBHOOK_PORT` | Webhook port | `8888` | No |
| `WEBHOOK_HEALTH_PORT` | Optional separate port for `/healthz` and `/ready` | Webhook port | No |
| `WEBHOOK_HEALTH_HOST` | Bind address for a separate health listener | Same as `WEBHOOK_HOST` | No |
| `DOMAIN_FILTER` | Comma-separated list of exact Njalla zones to manage | All account zones | No |
| `DRY_RUN` | Read affected zones and plan the full batch without writing records | `false` | No |
| `NJALLA_API_URL` | Njalla JSON-RPC URL. Plain HTTP is allowed for loopback mocks | `https://njal.la/api/1/` | No |
| `NJALLA_CONNECT_TIMEOUT_SECS` | Timeout to connect to Njalla | `3` | No |
| `NJALLA_REQUEST_TIMEOUT_SECS` | Per-attempt Njalla deadline, including response body | `10` | No |
| `WEBHOOK_REQUEST_TIMEOUT_SECS` | Total deadline for a webhook request, including reads, lock wait, and retries | `60` | No |
| `GET_RECORDS_TIMEOUT_SECS` | Optional shorter total deadline for GET /records. `0` uses the webhook deadline | `0` | No |
| `NJALLA_MAX_RETRIES` | Retries per transient RPC failure, 0 to 10 after the initial attempt | `3` | No |
| `NJALLA_RETRY_BASE_MS` | Exponential backoff base, 1 to 10,000 ms (0 also allowed when retries are disabled). Each delay is capped at 10 seconds | `500` | No |
| `RUST_LOG` | Application log level | `info` | No |

Leaving `DOMAIN_FILTER` unset or empty manages all domains in your Njalla
account, matching `external-dns --domain-filter=""` and the Compose configuration.
The webhook ignores blank comma-separated entries, so values containing only
whitespace or commas also manage all account domains.

The Njalla client uses `HTTPS_PROXY` and `NO_PROXY` for HTTPS egress.

Set `GET_RECORDS_TIMEOUT_SECS` below the client deadline so the webhook can return
HTTP 504 before external-dns gives up. The Nix-built image and Compose probe
`/healthz` on the configured health listener, falling back to the webhook
listener when no separate health port is configured.

The webhook API trusts its callers. For Kubernetes, prefer a sidecar with the
webhook bound to loopback and a separate probe port. For a separate Deployment,
restrict access to the webhook Service to external-dns. A write already in
flight can continue after the webhook returns HTTP 504. Shutdown waits for it
to settle under the Njalla timeout and retry settings.

### Example .env file

```env
NJALLA_API_TOKEN=your-njalla-api-token-here
WEBHOOK_HOST=all
WEBHOOK_PORT=8888
DOMAIN_FILTER=example.com,example.org
RUST_LOG=info
DRY_RUN=false
# Optional: return 504 before the client deadline
# GET_RECORDS_TIMEOUT_SECS=10
NJALLA_MAX_RETRIES=3
NJALLA_RETRY_BASE_MS=500
```

## Kubernetes Deployment

### Complete Production Setup

#### 1. Create Namespace and Secret

```yaml
apiVersion: v1
kind: Namespace
metadata:
  name: external-dns
---
apiVersion: v1
kind: Secret
metadata:
  name: njalla-api-credentials
  namespace: external-dns
type: Opaque
stringData:
  api-token: "your-njalla-api-token-here"
```

#### 2. Deploy Njalla Webhook

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: njalla-webhook
  namespace: external-dns
spec:
  replicas: 1
  strategy:
    type: Recreate
  selector:
    matchLabels:
      app: njalla-webhook
  template:
    metadata:
      labels:
        app: njalla-webhook
    spec:
      terminationGracePeriodSeconds: 65
      containers:
      - name: njalla-webhook
        image: ghcr.io/douglaz/njalla-webhook:latest
        securityContext:
          allowPrivilegeEscalation: false
          readOnlyRootFilesystem: true
          runAsNonRoot: true
          capabilities:
            drop: ["ALL"]
        ports:
        - name: http
          containerPort: 8888
          protocol: TCP
        env:
        - name: NJALLA_API_TOKEN
          valueFrom:
            secretKeyRef:
              name: njalla-api-credentials
              key: api-token
        - name: WEBHOOK_HOST
          value: "all"
        - name: WEBHOOK_PORT
          value: "8888"
        - name: DOMAIN_FILTER
          value: "example.com,example.org"  # Your domains
        - name: RUST_LOG
          value: "info"
        livenessProbe:
          httpGet:
            path: /healthz
            port: 8888
          initialDelaySeconds: 10
          periodSeconds: 30
        readinessProbe:
          httpGet:
            path: /healthz
            port: 8888
          initialDelaySeconds: 5
          periodSeconds: 10
        resources:
          requests:
            memory: "128Mi"
            cpu: "50m"
          limits:
            memory: "128Mi"
            cpu: "200m"
---
apiVersion: v1
kind: Service
metadata:
  name: njalla-webhook
  namespace: external-dns
spec:
  selector:
    app: njalla-webhook
  ports:
  - name: http
    port: 8888
    targetPort: 8888
```

#### 3. Deploy External-DNS

```yaml
apiVersion: v1
kind: ServiceAccount
metadata:
  name: external-dns
  namespace: external-dns
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: external-dns
rules:
- apiGroups: [""]
  resources: ["services", "endpoints", "pods"]
  verbs: ["get", "watch", "list"]
- apiGroups: ["extensions", "networking.k8s.io"]
  resources: ["ingresses"]
  verbs: ["get", "watch", "list"]
- apiGroups: [""]
  resources: ["nodes"]
  verbs: ["list"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: external-dns
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: external-dns
subjects:
- kind: ServiceAccount
  name: external-dns
  namespace: external-dns
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: external-dns
  namespace: external-dns
spec:
  replicas: 1
  selector:
    matchLabels:
      app: external-dns
  template:
    metadata:
      labels:
        app: external-dns
    spec:
      serviceAccountName: external-dns
      containers:
      - name: external-dns
        image: registry.k8s.io/external-dns/external-dns:v0.14.0
        args:
        - --source=ingress
        - --source=service
        # Webhook provider configuration
        - --provider=webhook
        - --webhook-provider-url=http://njalla-webhook:8888
        # Domain filters (must match webhook configuration)
        - --domain-filter=example.com
        - --domain-filter=example.org
        # Registry for ownership
        - --registry=txt
        - --txt-owner-id=njalla-webhook
        - --txt-prefix=_externaldns.
        # Sync policy
        - --interval=1m
        - --log-level=info
        resources:
          requests:
            memory: "128Mi"
            cpu: "50m"
          limits:
            memory: "128Mi"
            cpu: "200m"
```

#### 4. Test with an Ingress

```yaml
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: example-app
  namespace: default
  annotations:
    # Optional: explicitly set the hostname
    external-dns.alpha.kubernetes.io/hostname: app.example.com
spec:
  ingressClassName: nginx
  rules:
  - host: app.example.com
    http:
      paths:
      - path: /
        pathType: Prefix
        backend:
          service:
            name: example-service
            port:
              number: 80
  tls:
  - hosts:
    - app.example.com
    secretName: app-example-com-tls
```

## External-DNS Integration

### How It Works

1. **External-DNS** watches for Kubernetes resources (Ingresses, Services) with DNS annotations
2. **External-DNS** detects changes and calls the webhook provider
3. **Njalla Webhook** receives the changes and translates them to Njalla API calls
4. **Njalla API** updates the actual DNS records

### Supported Record Types

- **A** - IPv4 addresses
- **AAAA** - IPv6 addresses
- **CNAME** - Canonical names
- **TXT** - Text records (used for ownership)
- **MX** - Mail exchange (with priority)
- **SRV** - Service records

### Annotations

Use these annotations on your Ingress/Service resources:

```yaml
metadata:
  annotations:
    # Set custom hostname (otherwise uses spec.rules[].host)
    external-dns.alpha.kubernetes.io/hostname: "custom.example.com"

    # Set TTL for the DNS record
    external-dns.alpha.kubernetes.io/ttl: "300"

    # Control which external-dns instance manages this
    external-dns.alpha.kubernetes.io/controller: "njalla"
```

## API Documentation

### Endpoints

| Endpoint | Method | Description | Response |
|----------|--------|-------------|----------|
| `/` | GET | Negotiate the webhook format and domain filter | Object with an `include` list |
| `/healthz` | GET | Process liveness | `{"status": "healthy", "version": "..."}` |
| `/ready` | GET | Check Njalla domain listing | 200 when listing succeeds |
| `/records` | GET | List DNS records | Array of records |
| `/records` | POST | Apply changes | `204 No Content` on success |
| `/adjustendpoints` | POST | Adjust endpoints | Returns input unchanged |

### Webhook Protocol

The webhook implements the [External-DNS Webhook Provider](https://github.com/kubernetes-sigs/external-dns/blob/master/docs/tutorials/webhook-provider.md) specification.

`GET /` negotiates `application/external.dns.webhook+json;version=1` and returns
the v1 `include` array. Custom clients should request v1 or omit `Accept` on this
route. A request that accepts only `application/json` receives 406 on `GET /`.

`GET /records` and `POST /adjustendpoints` support both the v1 media type and
`application/json` in `Accept` and return the selected type. Both JSON POST
routes accept either type in `Content-Type`. Request bodies are limited to 1 MiB,
change batches to 10,000 targets, and each Njalla response to 4 MiB.

#### GET /records

Query parameters:
- `zone` - Select a single managed DNS zone

Inventory and changes use the most specific matching managed zone, including
affixed apex TXT registry names. Records stored in a parent zone are omitted
when their names route to a managed child zone, including in a single-zone query.

Response:
```json
[
  {
    "dnsName": "www.example.com",
    "targets": ["target.example.com"],
    "recordType": "CNAME",
    "recordTTL": 300
  }
]
```

The endpoint returns a 5xx error if any selected zone cannot be read.
CNAME targets may contain underscores. MX targets use `preference name`,
including `0 .` for a null MX. SRV targets use `priority weight port name`.
TXT values are presented individually for compatibility with the TXT registry.

#### POST /records

Request body:
```json
{
  "create": [
    {
      "dnsName": "new.example.com",
      "targets": ["new-target.example.com"],
      "recordType": "CNAME",
      "recordTTL": 300
    }
  ],
  "delete": [
    {
      "dnsName": "old.example.com",
      "targets": ["old-target.example.com"],
      "recordType": "CNAME"
    }
  ],
  "updateOld": [],
  "updateNew": []
}
```

Successful requests return `204 No Content` with an empty response body.

For backward compatibility, the webhook also accepts the older PascalCase keys (`Create`, `UpdateOld`, `UpdateNew`, `Delete`).

The webhook reads every affected zone and validates the full batch before
writing. Dry-run performs the same reads and validation. One webhook replica per
set of zones is supported.

Additions and edits normally precede removals. To switch between a CNAME and
A/AAAA records at the same owner, put the new records in `create` and all
conflicting old records in `delete`. The webhook rejects an incomplete
transition. It removes the explicitly deleted blockers immediately before
creating the replacement.

Njalla has no atomic batch operation. If a replacement fails after removing a
blocker, the owner can be temporarily missing records. Replaying the batch
reconciles missing operations. When a positive `recordTTL` is supplied, the
webhook requires the mutation result or ambiguous-add lookup to confirm the
exact TTL. A missing or different TTL returns 502, including when Njalla
normalizes a requested value.

Njalla rejects TXT writes containing literal double quotes or empty data.

## Troubleshooting

### Common Issues

#### 1. Webhook Not Receiving Requests

Check external-dns can reach the webhook:
```bash
# From external-dns pod
kubectl exec -n external-dns deployment/external-dns -- \
  wget -O- http://njalla-webhook:8888/healthz
```

#### 2. Authentication Failed

Grant the token `list-records`, `add-record`, `edit-record`, and `remove-record`
for the configured zones. Without a filter, the webhook also needs `list-domains`
to discover zones.
A request to `/ready` also checks whether the token can list account domains.

#### 3. Domain Not Found

Check domain filter matches:
```bash
kubectl logs -n external-dns deployment/njalla-webhook | grep -i domain
```

#### 4. Records Not Created

Enable debug logging:
```bash
kubectl set env -n external-dns deployment/njalla-webhook RUST_LOG=debug
kubectl set env -n external-dns deployment/external-dns --log-level=debug
```

### Debugging Commands

```bash
# Check webhook logs
kubectl logs -n external-dns deployment/njalla-webhook -f

# Check external-dns logs
kubectl logs -n external-dns deployment/external-dns -f

# List current records via webhook
kubectl exec -n external-dns deployment/njalla-webhook -- \
  wget -qO- "http://localhost:8888/records?zone=example.com"

# Check connectivity
kubectl exec -n external-dns deployment/external-dns -- \
  nslookup njalla-webhook.external-dns.svc.cluster.local
```

## Development

### Prerequisites

- Rust with Cargo or Nix with flakes enabled
- Njalla account with API access
- (Optional) Kubernetes cluster for testing

### Local Development

```bash
# Clone and enter directory
git clone https://github.com/douglaz/njalla-webhook
cd njalla-webhook

# Copy environment template
cp .env.example .env
# Edit .env with your API token

# Run in development mode
cargo run

# Or with Nix
nix develop
cargo watch -x run
```

### Testing

```bash
# Unit and HTTP integration tests with a local mock
cargo test --locked --all-targets

# Check configuration with Docker Compose and Python 3
python3 tests/compose.py

# With logging
RUST_LOG=debug cargo test -- --nocapture

# Test specific module
cargo test njalla::
```

### Building

```bash
# Development build
cargo build

# Release build (optimized)
cargo build --release

# Docker image
docker build -t njalla-webhook:local .

# With Nix
nix build .#dockerImage
```

### Project Structure

```
njalla-webhook/
├── src/
│   ├── main.rs           # Entry point
│   ├── config.rs         # Configuration
│   ├── error.rs          # Error handling
│   ├── njalla/
│   │   ├── mod.rs        # Module definition
│   │   ├── client.rs     # Njalla API client
│   │   └── types.rs      # API types
│   └── webhook/
│       ├── mod.rs        # Module definition
│       ├── handlers.rs   # Request handlers
│       ├── routes.rs     # Route setup
│       └── types.rs      # External-DNS types
├── Cargo.toml            # Dependencies
├── Dockerfile            # Container build
├── flake.nix            # Nix configuration
└── .github/
    └── workflows/
        └── ci.yml       # GitHub Actions
```

## Security

- **API Token**: Never logged or exposed
- **TLS Only**: Njalla API communication over HTTPS
- **Domain Filtering**: Restrict manageable domains
- **No State Storage**: Stateless operation
- **Minimal Permissions**: No filesystem access needed
- **Container Security**: Runs as non-root user

## Contributing

1. Fork the repository
2. Create your feature branch (`git checkout -b feature/amazing`)
3. Write tests for your changes
4. Ensure all tests pass (`cargo test`)
5. Format code (`cargo fmt`)
6. Commit changes (`git commit -m 'Add amazing feature'`)
7. Push to branch (`git push origin feature/amazing`)
8. Open a Pull Request

## License

MIT License - see [LICENSE](LICENSE) file for details

## Support

- **Issues**: [GitHub Issues](https://github.com/douglaz/njalla-webhook/issues)
- **External-DNS**: [External-DNS Docs](https://github.com/kubernetes-sigs/external-dns)
- **Njalla API**: [Njalla API Docs](https://njal.la/api/)

## Acknowledgments

- [External-DNS](https://github.com/kubernetes-sigs/external-dns) team for the webhook specification
- [Njalla](https://njal.la) for privacy-focused domain services
- Rust community for excellent async ecosystem
