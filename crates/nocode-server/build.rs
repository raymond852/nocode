fn main() {
    // web/ 静态资源由 include_dir 编译期内嵌；文件变化必须触发重编译
    println!("cargo:rerun-if-changed=web");
    // 浏览器扩展同理（/api/browser/extension.zip 从这里现打）
    println!("cargo:rerun-if-changed=browser-extension");
}
