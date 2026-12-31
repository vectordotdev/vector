package metadata

remap: {
	#Expression: {
		anchor:      name
		name:        string
		title:       string
		description: string
		return:      string

		grammar?:         #Grammar
		characteristics?: remap.#Characteristics
		examples:         [remap.#Example, ...remap.#Example]
	}

	#Grammar: {
		source: string
		definitions: [string]~(Name,_): {
			name:             Name
			description:      string
			characteristics?: remap.#Characteristics
			enum?:            #Enum
			examples?:        [string, ...string]
		}
	}

	expressions: [string]~(Name,_): #Expression & {
		name: Name
	}
}
