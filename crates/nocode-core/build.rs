fn main() {
    // 内置技能由 include_dir 编译期内嵌；增删文件也要触发重编译（改内容由 include_bytes! 跟踪）
    println!("cargo:rerun-if-changed=src/builtin_skills");
}
