//! Prints the CRDs of multica-fleet as YAML: `cargo run -p api --bin crdgen > charts/multica-fleet/crds/crds.yaml`.

fn main() {
    print!("{}", api::crds_yaml());
}
