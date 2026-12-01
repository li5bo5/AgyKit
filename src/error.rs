/// 创建人类可读的文件损坏中文错误提示
pub fn file_corrupted_error(file_name: &str, file_path: &str, original_error: &str) -> String {
    format!(
        "数据文件 {} 已损坏或无法读取（路径: {}，原因: {}）",
        file_name, file_path, original_error
    )
}
