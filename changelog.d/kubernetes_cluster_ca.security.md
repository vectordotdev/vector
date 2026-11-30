The `kubernetes_logs` source now trusts only the configured cluster CA when
connecting to the Kubernetes API server with a custom CA. Update the kubeconfig
CA bundle if your connection relies on an additional CA from the system trust
store.

authors: pront
