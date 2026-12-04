use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use kaveon_core::{BatchOperator, Result};

pub struct UnionOperator {
    inputs: Vec<Box<dyn BatchOperator>>,
    current: usize,
    schema: SchemaRef,
}

impl UnionOperator {
    pub fn new(inputs: Vec<Box<dyn BatchOperator>>) -> Self {
        let schema = inputs[0].schema().clone();
        Self {
            inputs,
            current: 0,
            schema,
        }
    }

    /// Build a UNION operator using the common SQL output type of all branch
    /// columns. Casts are applied batch-wise so dictionaries and nullable
    /// branch literals are normalized before batches are exposed downstream.
    pub fn new_coercing(inputs: Vec<Box<dyn BatchOperator>>) -> Result<Self> {
        let schemas = inputs
            .iter()
            .map(|input| input.schema().clone())
            .collect::<Vec<_>>();
        let schema = crate::coerce::common_setop_schema(&schemas)?;
        let inputs = inputs
            .into_iter()
            .map(|input| {
                Box::new(crate::coerce::CoerceOperator::new(input, schema.clone()))
                    as Box<dyn BatchOperator>
            })
            .collect();
        let mut operator = Self::new(inputs);
        operator.schema = schema;
        Ok(operator)
    }
}

impl BatchOperator for UnionOperator {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        while self.current < self.inputs.len() {
            if let Some(batch) = self.inputs[self.current].next_batch()? {
                return Ok(Some(batch));
            }
            self.current += 1;
        }
        Ok(None)
    }
}
