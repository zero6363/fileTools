fn main() {
    slint_build::compile("../../ui/app.slint").expect("failed to compile Slint UI");

    // Windows：把 ui/app.ico 编进 exe，资源管理器/任务栏才会显示应用图标。
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("../../ui/app.ico");
        resource
            .compile()
            .expect("failed to compile Windows icon resource");
    }
}
