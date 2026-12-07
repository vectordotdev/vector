package metadata

administration: {
	#Role: {
		name:         string
		title:        string
		description?: string
		sub_roles: [string]~(SubName,_): {
			name:        SubName
			title:       string
			description: string
		}
	}

	#Roles: [string]~(Name,_): #Role & {
		name: Name
	}

	roles: #Roles
}
