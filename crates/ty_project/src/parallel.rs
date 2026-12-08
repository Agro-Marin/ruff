use rayon::iter::ParallelIterator;

use crate::{Db, ProjectDatabase};

pub fn minimum_parallel_job_len(item_count: usize, maximum: usize) -> usize {
    const TARGET_JOBS_PER_THREAD: usize = 4;

    let target_jobs = rayon::current_num_threads().saturating_mul(TARGET_JOBS_PER_THREAD);
    item_count.div_ceil(target_jobs).clamp(1, maximum.max(1))
}

pub trait ParallelIteratorExt: ParallelIterator + Sized {
    fn map_with_db<Output>(
        self,
        db: &dyn Db,
        map: impl Fn(&dyn Db, Self::Item) -> Output + Send + Sync,
    ) -> impl ParallelIterator<Item = Output>
    where
        Output: Send,
    {
        self.map_with(ParallelDb(Db::dyn_clone(db)), move |db, item| {
            salsa::attach_allow_change(&*db.0, || map(&*db.0, item))
        })
    }

    fn for_each_with_project_db(
        self,
        db: &ProjectDatabase,
        op: impl Fn(&ProjectDatabase, Self::Item) + Send + Sync,
    ) {
        self.for_each_with(db.clone(), move |db, item| {
            salsa::attach_allow_change(db, || op(db, item));
        });
    }
}

impl<Iter> ParallelIteratorExt for Iter where Iter: ParallelIterator {}

struct ParallelDb(Box<dyn Db>);

impl Clone for ParallelDb {
    fn clone(&self) -> Self {
        Self(Db::dyn_clone(&*self.0))
    }
}
