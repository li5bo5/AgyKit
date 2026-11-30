use thiserror::Error;

#[derive(Error, Debug)]
pub enum AppError {
    #[error("网络请求失败: {0}")]
    Network(#[from] reqwest::Error),

    #[error("授权认证失败: {0}")]
    OAuth(String),

    #[error("账号操作失败: {0}")]
    Account(String),

    #[error("未知错误: {0}")]
    Unknown(String),
}

/// 创建人类可读的文件损坏中文错误提示
pub fn file_corrupted_error(file_name: &str, file_path: &str, original_error: &str) -> String {
    format!(
        "数据文件 {} 已损坏或无法读取（路径: {}，原因: {}）",
        file_name, file_path, original_error
    )
}

pub type AppResult<T> = Result<T, AppError>;
