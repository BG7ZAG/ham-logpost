fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/logo.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/logo.ico");
        res.set("ProductName", "HamLogPost（日志驿站）");
        res.set(
            "FileDescription",
            "HamLogPost 业余无线电本机 UDP 日志汇聚与实时推送工具",
        );
        if let Err(err) = res.compile() {
            panic!("failed to compile Windows icon resource: {err}");
        }
    }
}
