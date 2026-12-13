mod honda;
mod mazda;

use crate::Profile;

pub(crate) fn builtins() -> [Profile; 2] {
    [honda::profile(), mazda::profile()]
}
