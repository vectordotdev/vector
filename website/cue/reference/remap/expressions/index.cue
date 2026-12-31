package metadata

remap: expressions: index: {
	title: "Index"
	description: """
		An _index_ expression denotes an element of an array. Array indices in VRL start at zero.

		Reading past the end of an array returns `null`. Assigning a value past the end extends
		the array and fills any gaps with `null`.
		"""
	return: """
		Returns the element at the given index, or `null` if the index is out of bounds.
		"""

	grammar: {
		source: """
			"[" ~ index ~ "]"
			"""
		definitions: {
			index: {
				description: """
					The `index` represents the zero-based position of the element.
					"""

				characteristics: {
					zero_based: {
						title: "Zero-based indices"
						description: """
							Indexes are zero-based where `0` represents the first array element.
							"""
					}
				}
			}
		}
	}

	examples: [
		{
			title: "Array index expression"
			input: log: array: ["first", "second"]
			source: #"""
				.array[0]
				"""#
			return: "first"
		},
		{
			title: "Read the last element and one past the end"
			input: log: array: ["first", "second"]
			source: #"""
				[.array[1], .array[2]]
				"""#
			return: ["second", null]
		},
		{
			title: "Assign past the end of an array"
			input: log: array: ["first", "second"]
			source: #"""
				.array[3] = "fourth"
				.array
				"""#
			return: ["first", "second", null, "fourth"]
		},
	]
}
