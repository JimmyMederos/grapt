//! A gateway read reaches no store or connection, so it cannot write.
fn probe(gateway: grapt_inbox::InboxGateway) {
    let _read = gateway.read(|inbox| inbox.store().connection().is_autocommit());
}

fn main() {}
