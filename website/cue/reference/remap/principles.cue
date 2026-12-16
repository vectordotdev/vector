package metadata

remap: {
	#Principle: {
		anchor:      name
		name:        string
		title:       string
		description: string
	}

	principles: [string]~(Name,_): #Principle & {
		name: Name
	}
}
