// 嵌入 exe 图标资源(资源管理器/任务栏显示), 失败不影响编译
fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        match winresource::WindowsResource::new()
            .set_icon("assets/autodl.ico")
            .compile()
        {
            Ok(_) => println!("cargo:warning=icon resource embedded"),
            Err(e) => println!("cargo:warning=icon embed skipped: {}", e),
        }
    }
}
