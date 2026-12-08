//! transaction 数据访问：参数化 SQL 读写与数据库行 → 领域对象。
//!
//! 约定（见数据表结构设计第 4.1 节）：
//! - 所有读取/修改/删除都必须同时按 `user_id` 过滤，跨用户访问表现为“不存在”；
//! - 用户输入全部通过参数绑定，禁止拼接进 SQL；
//! - 时间只有一列 ISO 8601 字符串：范围比较与排序都用 SQLite
//!   的 `julianday()`，跨时区偏移也能正确比较时间点；
//! - 列表固定排序 `julianday(occurred_at) ASC, id ASC`；
//! - 汇总按 `currency` / `type` / `category` 聚合，不同币种绝不跨币种相加。

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::domain::transaction::{
    CategoryTotal, CurrencySummary, DEFAULT_CURRENCY, Summary, Transaction, TransactionFilter,
    TransactionType,
};
use crate::error::AppError;

/// 查询列（顺序与 [`row_to_transaction`] 保持一致）。
const SELECT_COLUMNS: &str = "id, user_id, type, amount, currency, category, description, occurred_at, created_at, updated_at";

/// 插入一条收支记录。
pub fn insert(conn: &Connection, transaction: &Transaction) -> Result<(), AppError> {
    conn.execute(
        "INSERT INTO transactions (
            id, user_id, type, amount, currency, category, description,
            occurred_at, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            transaction.id,
            transaction.user_id,
            transaction.r#type.as_str(),
            transaction.amount,
            transaction.currency,
            transaction.category,
            transaction.description,
            transaction.occurred_at,
            transaction.created_at,
            transaction.updated_at,
        ],
    )?;
    Ok(())
}

/// 按（user_id, id）查询记录；不存在或不属于该用户都返回 `None`。
pub fn get_by_id(
    conn: &Connection,
    user_id: &str,
    id: &str,
) -> Result<Option<Transaction>, AppError> {
    let sql = format!("SELECT {SELECT_COLUMNS} FROM transactions WHERE user_id = ?1 AND id = ?2");
    let transaction = conn
        .query_row(&sql, params![user_id, id], row_to_transaction)
        .optional()?;
    Ok(transaction)
}

/// 按筛选条件查询列表（严格按 user_id 隔离）。
pub fn list(
    conn: &Connection,
    user_id: &str,
    filter: &TransactionFilter,
) -> Result<Vec<Transaction>, AppError> {
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM transactions
         WHERE user_id = ?1
           AND (?2 IS NULL OR type = ?2)
           AND (?3 IS NULL OR category = ?3)
           AND (?4 IS NULL OR currency = ?4)
           AND (?5 IS NULL OR julianday(occurred_at) >= julianday(?5))
           AND (?6 IS NULL OR julianday(occurred_at) <= julianday(?6))
         ORDER BY julianday(occurred_at) ASC, id ASC"
    );
    let type_value = filter.r#type.map(TransactionType::as_str);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![
            user_id,
            type_value,
            filter.category.as_deref(),
            filter.currency.as_deref(),
            filter.from.as_deref(),
            filter.to.as_deref(),
        ],
        row_to_transaction,
    )?;

    let mut transactions = Vec::new();
    for row in rows {
        transactions.push(row?);
    }
    Ok(transactions)
}

/// 用给定实体整体覆盖一条已有记录；返回是否命中（调用方负责先确认存在）。
pub fn update(conn: &Connection, transaction: &Transaction) -> Result<bool, AppError> {
    let affected = conn.execute(
        "UPDATE transactions
         SET type = ?1, amount = ?2, currency = ?3, category = ?4, description = ?5,
             occurred_at = ?6, updated_at = ?7
         WHERE user_id = ?8 AND id = ?9",
        params![
            transaction.r#type.as_str(),
            transaction.amount,
            transaction.currency,
            transaction.category,
            transaction.description,
            transaction.occurred_at,
            transaction.updated_at,
            transaction.user_id,
            transaction.id,
        ],
    )?;
    Ok(affected > 0)
}

/// 按（user_id, id）删除；返回是否命中。
pub fn delete(conn: &Connection, user_id: &str, id: &str) -> Result<bool, AppError> {
    let affected = conn.execute(
        "DELETE FROM transactions WHERE user_id = ?1 AND id = ?2",
        params![user_id, id],
    )?;
    Ok(affected > 0)
}

/// 基础汇总：按币种、类型、分类聚合，不同币种之间绝不跨币种相加。
///
/// 顶层字段是“主币种”的汇总：主币种为 `filter.currency`，缺省为
/// [`DEFAULT_CURRENCY`]；`by_currency` 按币种升序给出各币种独立汇总。
/// `category` 为 NULL 的记录只计入总额，不生成 `by_category` 行；
/// `by_category` 按 category 升序（BTreeMap 保证稳定输出）。
pub fn summarize(
    conn: &Connection,
    user_id: &str,
    filter: &TransactionFilter,
) -> Result<Summary, AppError> {
    let sql = "SELECT currency, type, category, SUM(amount) FROM transactions
               WHERE user_id = ?1
                 AND (?2 IS NULL OR type = ?2)
                 AND (?3 IS NULL OR category = ?3)
                 AND (?4 IS NULL OR currency = ?4)
                 AND (?5 IS NULL OR julianday(occurred_at) >= julianday(?5))
                 AND (?6 IS NULL OR julianday(occurred_at) <= julianday(?6))
               GROUP BY currency, type, category";
    let type_value = filter.r#type.map(TransactionType::as_str);
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params![
        user_id,
        type_value,
        filter.category.as_deref(),
        filter.currency.as_deref(),
        filter.from.as_deref(),
        filter.to.as_deref(),
    ])?;

    // 币种 → (收入合计, 支出合计)
    let mut totals_by_currency: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    // 币种 → 分类 → (收入合计, 支出合计)
    let mut categories_by_currency: BTreeMap<String, BTreeMap<String, (i64, i64)>> =
        BTreeMap::new();

    while let Some(row) = rows.next()? {
        let currency: String = row.get(0)?;
        let raw_type: String = row.get(1)?;
        let category: Option<String> = row.get(2)?;
        let amount: i64 = row.get(3)?;

        let r#type = TransactionType::parse(&raw_type)
            .map_err(|_| AppError::internal("invalid transaction type stored in database"))?;

        let totals = totals_by_currency.entry(currency.clone()).or_insert((0, 0));
        match r#type {
            TransactionType::Income => totals.0 += amount,
            TransactionType::Expense => totals.1 += amount,
        }
        if let Some(category) = category {
            let totals = categories_by_currency
                .entry(currency)
                .or_default()
                .entry(category)
                .or_insert((0, 0));
            match r#type {
                TransactionType::Income => totals.0 += amount,
                TransactionType::Expense => totals.1 += amount,
            }
        }
    }

    let by_currency: Vec<CurrencySummary> = totals_by_currency
        .into_iter()
        .map(|(currency, (income, expense))| {
            let by_category = categories_by_currency
                .remove(&currency)
                .unwrap_or_default()
                .into_iter()
                .map(|(category, (income, expense))| CategoryTotal {
                    category,
                    income,
                    expense,
                })
                .collect();
            CurrencySummary {
                currency,
                income_total: income,
                expense_total: expense,
                net_total: income - expense,
                by_category,
            }
        })
        .collect();

    let headline_currency = filter
        .currency
        .clone()
        .unwrap_or_else(|| DEFAULT_CURRENCY.to_string());
    let headline = by_currency
        .iter()
        .find(|summary| summary.currency == headline_currency);
    let (income_total, expense_total, net_total, by_category) = match headline {
        Some(summary) => (
            summary.income_total,
            summary.expense_total,
            summary.net_total,
            summary.by_category.clone(),
        ),
        None => (0, 0, 0, Vec::new()),
    };

    Ok(Summary {
        currency: headline_currency,
        income_total,
        expense_total,
        net_total,
        by_category,
        by_currency,
    })
}

/// 数据库行 → 领域对象。
fn row_to_transaction(row: &Row<'_>) -> rusqlite::Result<Transaction> {
    let raw_type: String = row.get(2)?;
    let r#type = TransactionType::parse(&raw_type).map_err(|_| {
        rusqlite::Error::InvalidColumnType(2, "type".to_string(), rusqlite::types::Type::Text)
    })?;
    Ok(Transaction {
        id: row.get(0)?,
        user_id: row.get(1)?,
        r#type,
        amount: row.get(3)?,
        currency: row.get(4)?,
        category: row.get(5)?,
        description: row.get(6)?,
        occurred_at: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}
