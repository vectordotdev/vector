The `reduce` transform no longer merges a field twice when its `merge_strategies` key is a quoted path such as `'"a-b"'`. These fields were also merged by the default strategy, so a `sum` over 1 and 2 gave 6 instead of 3, and an `array` strategy contained every value twice.

authors: armleth
