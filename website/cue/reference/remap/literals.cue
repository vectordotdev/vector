package metadata

remap: {
	#Literal: {
		name:            string
		title:           string
		description:     string
		characteristics: remap.#Characteristics
		examples:        [string, ...string]
	}

	literals: [string]~(Name,_): #Literal & {
		name: Name
	}
}
