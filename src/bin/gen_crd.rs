use kube::CustomResourceExt;
use rind::crd::DnsRecord;

fn main() {
    let crd = DnsRecord::crd();
    print!(
        "{}",
        serde_json::to_string_pretty(&crd).expect("failed to serialize CRD")
    );
}
