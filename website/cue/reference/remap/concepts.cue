package metadata

remap: {
	#Concept: {
		anchor:      name
		name:        string
		title:       string
		description: string

		characteristics: remap.#Characteristics
	}

	concepts: [string]~(Name,_): #Concept & {
		name: Name
	}
}
