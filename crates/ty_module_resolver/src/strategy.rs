use std::convert::Infallible;

#[doc = " Generic handling of two possible approaches to an Error:"]
#[doc = ""]
#[doc = " * [`FallibleStrategy`]: The code should simply fail"]
#[doc = " * [`UseDefaultStrategy`]: The code should apply default values and never fail"]
#[doc = ""]
#[doc = " Any function that wants to be made generic over these approaches should be changed thusly."]
#[doc = ""]
#[doc = " Old:"]
#[doc = ""]
#[doc = " ```ignore"]
#[doc = " fn do_thing()"]
#[doc = "     -> Result<T, E>"]
#[doc = " {"]
#[doc = "     let x = something_fallible()?;"]
#[doc = "     Ok(x)"]
#[doc = " }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " New:"]
#[doc = ""]
#[doc = " ```ignore"]
#[doc = " fn do_thing<Strategy: MisconfigurationStrategy>(strategy: &Strategy)"]
#[doc = "     -> Result<T, Strategy::Error<E>>"]
#[doc = " {"]
#[doc = "     let x = strategy.fallback(something_fallible(), |err| {"]
#[doc = "         tracing::debug!(\"Failed to get value: {err}\");"]
#[doc = "         MyType::default()"]
#[doc = "     })?;"]
#[doc = "     Ok(x)"]
#[doc = " }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The key trick is instead of returning `Result<T, E>` your function should"]
#[doc = " return `Result<T, Strategy::Error<E>>`. Which simplifies to:"]
#[doc = ""]
#[doc = " * [`FallibleStrategy`]: `Result<T, E>`"]
#[doc = " * [`UseDefaultStrategy`]: `Result<T, Infallible>` ~= `T`"]
#[doc = ""]
#[doc = " Notably, if your function returns `Result<T, Strategy::Error<E>>` you will"]
#[doc = " be *statically prevented* from returning an `Err` without going through"]
#[doc = " [`MisconfigurationStrategy::fallback`][] or [`MisconfigurationStrategy::fallback_opt`][]"]
#[doc = " which ensure you're handling both approaches (or you wrote an `unwrap` but"]
#[doc = " those standout far more than adding a new `?` to a function that must be able to Not Fail)."]
#[doc = ""]
#[doc = " Also, for any caller that passes in [`UseDefaultStrategy`], they will be able"]
#[doc = " to write `let Ok(val) = do_thing(&UseDefaultStrategy);` instead of having to"]
#[doc = " write an `unwrap()`."]
pub trait MisconfigurationStrategy {
    type Error<E>;

    fn fallback<T, E>(
        &self,
        result: Result<T, E>,
        fallback_fn: impl FnOnce(E) -> T,
    ) -> Result<T, Self::Error<E>>;

    fn fallback_opt<T, E>(
        &self,
        result: Result<T, E>,
        fallback_fn: impl FnOnce(E),
    ) -> Result<Option<T>, Self::Error<E>>;

    fn to_anyhow<T, E>(
        &self,
        result: Result<T, Self::Error<E>>,
    ) -> Result<T, Self::Error<anyhow::Error>>
    where
        anyhow::Error: From<E>;

    fn map_err<T, E1, E2>(
        &self,
        result: Result<T, Self::Error<E1>>,
        map_err: impl FnOnce(E1) -> E2,
    ) -> Result<T, Self::Error<E2>>;
}

#[derive(Default, Copy, Clone, Debug, PartialEq, Eq)]
pub struct UseDefaultStrategy;

impl MisconfigurationStrategy for UseDefaultStrategy {
    type Error<E> = Infallible;
    fn fallback<T, E>(
        &self,
        result: Result<T, E>,
        fallback_fn: impl FnOnce(E) -> T,
    ) -> Result<T, Self::Error<E>> {
        Ok(result.unwrap_or_else(fallback_fn))
    }

    fn fallback_opt<T, E>(
        &self,
        result: Result<T, E>,
        fallback_fn: impl FnOnce(E),
    ) -> Result<Option<T>, Self::Error<E>> {
        match result {
            Ok(val) => Ok(Some(val)),
            Err(e) => {
                fallback_fn(e);
                Ok(None)
            }
        }
    }

    fn to_anyhow<T, E>(
        &self,
        result: Result<T, Self::Error<E>>,
    ) -> Result<T, Self::Error<anyhow::Error>>
    where
        anyhow::Error: From<E>,
    {
        let Ok(val) = result;
        Ok(val)
    }

    fn map_err<T, E1, E2>(
        &self,
        result: Result<T, Self::Error<E1>>,
        _map_err: impl FnOnce(E1) -> E2,
    ) -> Result<T, Self::Error<E2>> {
        let Ok(val) = result;
        Ok(val)
    }
}

#[derive(Default, Copy, Clone, Debug, PartialEq, Eq)]
pub struct FallibleStrategy;

impl MisconfigurationStrategy for FallibleStrategy {
    type Error<E> = E;

    fn fallback<T, E>(
        &self,
        result: Result<T, E>,
        _fallback_fn: impl FnOnce(E) -> T,
    ) -> Result<T, Self::Error<E>> {
        result
    }

    fn fallback_opt<T, E>(
        &self,
        result: Result<T, E>,
        _fallback_fn: impl FnOnce(E),
    ) -> Result<Option<T>, Self::Error<E>> {
        result.map(Some)
    }

    fn to_anyhow<T, E>(
        &self,
        result: Result<T, Self::Error<E>>,
    ) -> Result<T, Self::Error<anyhow::Error>>
    where
        anyhow::Error: From<E>,
    {
        Ok(result?)
    }

    fn map_err<T, E1, E2>(
        &self,
        result: Result<T, Self::Error<E1>>,
        map_err: impl FnOnce(E1) -> E2,
    ) -> Result<T, Self::Error<E2>> {
        result.map_err(map_err)
    }
}
