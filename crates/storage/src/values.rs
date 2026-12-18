use crate::{Error, Result};
use rusqlite::{
    types::{FromSql, ToSqlOutput, Value, ValueRef},
    ToSql,
};

/// One owned boundary representation; domains do not depend on a driver's rows.
pub type Cell = Value;

fn value(parameter: &dyn ToSql) -> Result<Cell> {
    Ok(match parameter.to_sql()? {
        ToSqlOutput::Borrowed(value) => value.into(),
        ToSqlOutput::Owned(value) => value,
        _ => {
            return Err(Error::Configuration(
                "unsupported SQL parameter representation",
            ))
        }
    })
}

pub trait Params {
    fn values(self) -> Result<Vec<Cell>>;
}
impl Params for &[&dyn ToSql] {
    fn values(self) -> Result<Vec<Cell>> {
        self.iter().map(|v| value(*v)).collect()
    }
}
impl Params for [&dyn ToSql; 0] {
    fn values(self) -> Result<Vec<Cell>> {
        Ok(Vec::new())
    }
}
impl Params for Vec<Cell> {
    fn values(self) -> Result<Vec<Cell>> {
        Ok(self)
    }
}
impl Params for &[Cell] {
    fn values(self) -> Result<Vec<Cell>> {
        Ok(self.to_vec())
    }
}
macro_rules! arrays {
    ($($n:expr),*)=>{$(impl<T:ToSql> Params for [T;$n] {
        fn values(self)->Result<Vec<Cell>>{self.iter().map(|v|value(v)).collect()}
    })*}
}
arrays!(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16);

pub struct Row {
    pub(crate) columns: Vec<String>,
    pub(crate) values: Vec<Cell>,
}
pub trait RowIndex {
    fn offset(&self, row: &Row) -> Option<usize>;
}
impl RowIndex for usize {
    fn offset(&self, row: &Row) -> Option<usize> {
        (*self < row.values.len()).then_some(*self)
    }
}
impl RowIndex for &str {
    fn offset(&self, row: &Row) -> Option<usize> {
        row.columns.iter().position(|name| name == self)
    }
}
impl Row {
    pub fn get<I: RowIndex, T: FromSql>(&self, index: I) -> Result<T> {
        let index = index
            .offset(self)
            .ok_or(Error::Configuration("SQL result column not found"))?;
        let value = ValueRef::from(&self.values[index]);
        T::column_result(value).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(index, value.data_type(), Box::new(error))
                .into()
        })
    }
    pub fn column_count(&self) -> usize {
        self.values.len()
    }
    pub fn into_values(self) -> Vec<Cell> {
        self.values
    }
}

pub trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}
impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(Error::NoRows) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub struct Rows {
    pub(crate) rows: std::vec::IntoIter<Row>,
}
impl Rows {
    pub fn next(&mut self) -> Result<Option<Row>> {
        Ok(self.rows.next())
    }
}
