The `elasticsearch` sink now renders `request.headers` values as event templates, matching the documented behavior and the `http` sink. Previously the template string was sent literally.

authors: dmd4
