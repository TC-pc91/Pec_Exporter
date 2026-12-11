use std::env;

fn main() {
    println!("cargo:rerun-if-changed=assets/pec-exporter.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winres::WindowsResource::new();
        resource
            .set_icon("assets/pec-exporter.ico")
            .set("FileDescription", "Esportatore PEC")
            .set("ProductName", "Esportatore PEC")
            .set("CompanyName", "Tommaso Croce")
            .set(
                "Comments",
                "Autore: Tommaso Croce. Progetto personale, uso sperimentale, non utilizzare in produzione",
            );
        resource
            .compile()
            .expect("Impossibile incorporare icona e metadati Windows");
    }
}
