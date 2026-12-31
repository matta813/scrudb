# Kubernetes-Deployment (k3s / Flux GitOps)

Dieses Dokument beschreibt das gehärtete Basis-Deployment von **scrudb** auf Kubernetes (insbesondere k3s im Homelab) mithilfe der Kustomize-Manifeste in [`deploy/k8s/`](../deploy/k8s/).

> **Hinweis zum aktuellen Stand (Pre-v1.0):** `scrudb serve` ist aktuell noch ein Platzhalter in `crates/scrudb-server/src/runtime.rs` und beendet sich sofort mit Exit-Code `1`. Die Manifeste bilden die Ziel-Architektur für den produktiven Serverbetrieb ab und sind bereit für die Aktivierung, sobald der pgwire-Listener in `serve` verdrahtet ist.

## Enthaltene Manifeste

| Datei | Zweck |
| --- | --- |
| [`namespace.yaml`](../deploy/k8s/namespace.yaml) | Namespace `scrudb` mit Pod Security Standards (`enforce/audit/warn: restricted`) |
| [`service.yaml`](../deploy/k8s/service.yaml) | ClusterIP-Service (`scrudb:5432`) und Headless-Service (`scrudb-headless`) für stabile StatefulSet-DNS-Namen |
| [`statefulset.yaml`](../deploy/k8s/statefulset.yaml) | StatefulSet mit Non-Root (`65532:65532`), `readOnlyRootFilesystem`, `drop: [ALL]`, `emptyDir` (`/tmp`), PVC (`/data`), TCP-Probes und Ressourcen-Limits |
| [`pdb.yaml`](../deploy/k8s/pdb.yaml) | `PodDisruptionBudget` mit `minAvailable: 1` (verhindert unbeabsichtigte Evictions bei Single-Replica) |
| [`networkpolicy.yaml`](../deploy/k8s/networkpolicy.yaml) | Default-Deny Ingress; explizite Freigabe für Port `5432` nur für gelabelte Clients; Egress nur zu `kube-dns` |
| [`kustomization.yaml`](../deploy/k8s/kustomization.yaml) | Einstiegspunkt für `kubectl apply -k` und Flux `Kustomization` |

## Sicherheits-Baseline

Die Manifeste folgen dem `restricted`-Profil der Kubernetes Pod Security Standards und passen zum minimalen `scratch`-Container aus [`Dockerfile`](../Dockerfile):

- **Non-Root:** `runAsNonRoot: true`, `runAsUser: 65532`, `runAsGroup: 65532`, `fsGroup: 65532`
- **Read-Only Rootfs:** `readOnlyRootFilesystem: true`; schreibbar sind ausschließlich `/data` (PVC) und `/tmp` (`emptyDir`, `sizeLimit: 256Mi`)
- **Minimale Rechte:** `allowPrivilegeEscalation: false`, `capabilities.drop: [ALL]`, `seccompProfile.type: RuntimeDefault`, `automountServiceAccountToken: false`
- **Probes:** `tcpSocket` auf Port `pgwire` (`5432`), da das `scratch`-Image weder Shell noch `curl`/`nc` enthält
- **Image-Pinning:** Im Produktivbetrieb immer einen gepinnten Tag oder vorzugsweise einen SHA256-Digest verwenden (`git.scruzzi.com/homelab/scrudb:<tag>@sha256:<digest>`)

## Deployment mit Flux GitOps

### 1. GitRepository und Kustomization anlegen

Im Flux-Repository (z. B. `clusters/homelab/apps/scrudb/`):

```yaml
apiVersion: source.toolkit.fluxcd.io/v1
kind: GitRepository
metadata:
  name: scrudb
  namespace: flux-system
spec:
  interval: 5m
  url: https://git.scruzzi.com/homelab/scrudb
  ref:
    branch: main
---
apiVersion: kustomize.toolkit.fluxcd.io/v1
kind: Kustomization
metadata:
  name: scrudb
  namespace: flux-system
spec:
  interval: 10m
  path: ./deploy/k8s
  prune: true
  wait: true
  sourceRef:
    kind: GitRepository
    name: scrudb
  # Optional: Umgebungsspezifische Overrides (StorageClass, Image-Digest, Ressourcen)
  # patches:
  #   - ...
```

Für manuelle Tests oder Vorab-Validierung:

```bash
kubectl kustomize deploy/k8s
kubectl apply --dry-run=server -k deploy/k8s
```

### 2. Netzwerkzugriff freischalten

Die `NetworkPolicy` blockiert standardmäßig jeden eingehenden Traffic. Zugelassene Clients benötigen explizite Labels:

```bash
# Ziel-Namespace freigeben
kubectl label namespace <app-namespace> scrudb.scruzzi.com/access=allowed

# Client-Pods im Deployment/StatefulSet labeln:
# metadata.labels:
#   scrudb.scruzzi.com/client: "true"
```

### 3. Wartung & `PodDisruptionBudget`

Mit `replicas: 1` und `minAvailable: 1` blockiert das PDB freiwillige Evictions (z. B. bei `kubectl drain`). Das schützt eine einzelne Datenbank-Instanz vor versehentlicher Downtime. Für geplante Node-Upgrades sollte entweder:

1. ein definiertes Wartungsfenster genutzt und das PDB temporär angepasst werden, oder
2. nach Implementierung von Replikation/HA auf `replicas >= 2` skaliert werden.

## Ressourcen-Sizing

Startwerte in `statefulset.yaml`:

| Profil | CPU Request / Limit | Memory Request / Limit | PVC (`/data`) | Einsatzbereich |
| --- | --- | --- | --- | --- |
| **Minimal (Default)** | `100m` / `1` | `256Mi` / `1Gi` | `10Gi` | Homelab, Tests, kleine Workloads |
| **Medium** | `500m` / `2` | `1Gi` / `4Gi` | `50Gi` | Mehrere aktive Clients, mittlere Tabellen |
| **Größer** | `2` / `4` | `4Gi` / `16Gi` | `100Gi+` | Größere Pufferpools, analytische Abfragen (HTAP) |

- `/tmp` (`emptyDir`) ist auf `256Mi` begrenzt; bei größeren Sort-/Spill-Operationen entsprechend erhöhen.
- Auf k3s die passende `storageClassName` setzen (z. B. `local-path` oder `longhorn` für replizierte Volumes).

## Secret-Handling

**Niemals Klartext-Secrets (Passwörter, TLS-Private-Keys, Tokens) in Git committen!**

Empfohlene Wege im Flux-Setup:

1. **SOPS + age (Flux-native):** Secrets lokal mit `sops --encrypt` verschlüsseln und über `spec.decryption.provider: sops` in der Flux-`Kustomization` entschlüsseln.
2. **External Secrets Operator (ESO):** Secrets aus einem zentralen Secret-Store (z. B. Vault/OpenBao) als Kubernetes-`Secret` synchronisieren.
3. **TLS-Zertifikate:** Über `cert-manager` ausstellen lassen und read-only in den Pod mounten (für reloadable TLS-Konfiguration gemäß `crates/scrudb-protocol/src/auth.rs`).

## Backup & Restore

Da `scrudb` alle persistierten Daten (Pages, WAL, Katalog) unter `/data` ablegt, sollten Backups konsistent und versioniert erfolgen:

### Backup-Strategie

1. **Logisches Backup (empfohlen ab v1.0):** Regelmäßige Exports über pgwire/SQL-Dump bzw. `scrudb exec`/Backup-CLI als `CronJob` in einen S3-kompatiblen Object Storage (verschlüsselt).
2. **Volume-Snapshots (Longhorn / CSI):** Konsistente Block-Snapshots des PVCs `data-scrudb-0` mit definierter Retention (z. B. täglich, wöchentlich, monatlich).
3. **Aufbewahrungsort:** Offsite/getrennt vom k3s-Node speichern; `scrudb-egress`-`NetworkPolicy` bei Bedarf gezielt um das Backup-Ziel erweitern.

### Restore-Ablauf

1. StatefulSet auf `0` Replikate skalieren, damit keine parallelen Schreibzugriffe erfolgen:
   ```bash
   kubectl -n scrudb scale statefulset scrudb --replicas=0
   ```
2. Snapshot/Backup in das PVC `data-scrudb-0` zurückspielen (oder neues PVC aus `VolumeSnapshot` erzeugen).
3. Dateibesitzer/Rechte prüfen (`65532:65532`).
4. Integritätsprüfung mit `scrudb doctor --data-dir /data --json` (z. B. in einem kurzlebigen Debug-Job).
5. StatefulSet wieder auf `1` skalieren und Start/Readiness prüfen:
   ```bash
   kubectl -n scrudb scale statefulset scrudb --replicas=1
   kubectl -n scrudb rollout status statefulset/scrudb
   ```

> **Wichtig:** Restore-Tests regelmäßig in einem isolierten Namespace durchführen — ein ungetestetes Backup ist kein Backup.
