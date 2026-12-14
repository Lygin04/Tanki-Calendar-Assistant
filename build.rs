fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=assets/calendar.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/calendar.ico")
            .set("ProductName", "Tanki Calendar Assistant")
            .set("FileDescription", "Tanki Calendar Assistant")
            .set("OriginalFilename", "tanki-calendar.exe")
            .compile()?;
    }
    Ok(())
}
